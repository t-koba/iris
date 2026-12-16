use crate::connection::{SmbConnectionError, SmbResponse};
use crate::crypto::{
    derive_smb2_signing_key, smb311_initial_preauth_hash, smb311_update_preauth_hash,
    SmbSigningKey, SMB311_PREAUTH_HASH_BYTES,
};
use crate::packet::header::{
    Smb2Command, Smb2Header, SmbNtStatus, SMB2_FLAGS_RELATED_OPERATIONS, SMB2_FLAGS_SIGNED,
    SMB2_HEADER_BYTES,
};
use crate::transform::{is_smb3_transform, Smb3EncryptionContext, Smb3EncryptionKeys};
use crate::transport::DirectTcpTransport;
use std::collections::{HashMap, VecDeque};
use std::num::NonZeroUsize;
use std::sync::{Arc, Mutex};
use tokio::io::{AsyncRead, AsyncWrite};
use tokio::sync::{mpsc, oneshot, watch, Notify, OwnedSemaphorePermit, Semaphore};
use tokio::time::{sleep_until, timeout_at, Duration, Instant};

/// Lifecycle policy. Deadlines include admission, queueing, credits, writes and
/// responses. Capacity counts all admitted unsent commands, including the FIFO head.
#[derive(Clone, Copy, Debug)]
pub struct SmbActorConfig {
    pub request_timeout: Duration,
    pub queue_depth: NonZeroUsize,
}

impl Default for SmbActorConfig {
    fn default() -> Self {
        Self {
            request_timeout: Duration::from_secs(30),
            queue_depth: NonZeroUsize::new(256).expect("default queue depth is non-zero"),
        }
    }
}

impl SmbActorConfig {
    fn timeout_error(self) -> SmbConnectionError {
        SmbConnectionError::RequestTimedOut {
            seconds: self.request_timeout.as_secs(),
        }
    }
}
const TARGET_CREDITS: u16 = 256;

type ResponseResult = Result<SmbResponse, SmbConnectionError>;
type CompoundResponseResult = Result<Vec<SmbResponse>, SmbConnectionError>;

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct SmbCompoundRequest {
    pub command: Smb2Command,
    pub body: Vec<u8>,
    pub credit_charge: u16,
    pub related: bool,
}

#[derive(Clone)]
pub struct SmbConnectionActor {
    sender: mpsc::Sender<QueuedCommand>,
    capacity: Arc<Semaphore>,
    wake: Arc<Notify>,
    shutdown: watch::Sender<bool>,
    config: SmbActorConfig,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct SmbConnectionActorState {
    pub next_message_id: u64,
    pub session_id: u64,
    pub tree_id: u32,
    pub credit_request: u16,
    pub available_credits: u16,
    pub preauth_integrity_hash: [u8; SMB311_PREAUTH_HASH_BYTES],
    pub encryption_enabled: bool,
}

struct QueuedCommand {
    command: ActorCommand,
    deadline: Arc<Mutex<Instant>>,
    _permit: OwnedSemaphorePermit,
}

// Wake the actor when a calling future is dropped, even while credit-starved.
struct ReplyWaiter<T> {
    receiver: oneshot::Receiver<Result<T, SmbConnectionError>>,
    wake: Arc<Notify>,
}
impl<T> Drop for ReplyWaiter<T> {
    fn drop(&mut self) {
        // Close before notifying: another runtime thread may immediately poll
        // the actor, so notification alone could race receiver destruction.
        self.receiver.close();
        self.wake.notify_one();
    }
}

enum ActorCommand {
    Request {
        command: Smb2Command,
        body: Vec<u8>,
        credit_charge: u16,
        header_tree_id: Option<u32>,
        response_state_update: ResponseStateUpdate,
        response_tx: oneshot::Sender<ResponseResult>,
        response_signing: Option<PendingSigningKey>,
    },
    Compound {
        requests: Vec<SmbCompoundRequest>,
        response_tx: oneshot::Sender<CompoundResponseResult>,
    },
    #[cfg(test)]
    SetIds {
        session_id: u64,
        tree_id: u32,
        ack_tx: oneshot::Sender<Result<(), SmbConnectionError>>,
    },
    SetSigningKey {
        signing_key: SmbSigningKey,
        ack_tx: oneshot::Sender<Result<(), SmbConnectionError>>,
    },
    EnableEncryption {
        encryption: Box<Smb3EncryptionContext>,
        ack_tx: oneshot::Sender<Result<(), SmbConnectionError>>,
    },
    Snapshot {
        response_tx: oneshot::Sender<Result<SmbConnectionActorState, SmbConnectionError>>,
    },
}

enum PendingRequest {
    Single {
        command: Smb2Command,
        response_state_update: ResponseStateUpdate,
        response_tx: oneshot::Sender<ResponseResult>,
        signing_key: Option<SmbSigningKey>,
        async_id: Option<u64>,
        deadline: Arc<Mutex<Instant>>,
    },
    Compound {
        command: Smb2Command,
        index: usize,
        shared: Arc<Mutex<PendingCompound>>,
        async_id: Option<u64>,
        deadline: Arc<Mutex<Instant>>,
    },
}

struct PendingCompound {
    responses: Vec<Option<SmbResponse>>,
    response_tx: Option<oneshot::Sender<CompoundResponseResult>>,
}

struct OutboundRequest {
    command: Smb2Command,
    body: Vec<u8>,
    credit_charge: u16,
    header_tree_id: Option<u32>,
    response_state_update: ResponseStateUpdate,
    response_tx: oneshot::Sender<ResponseResult>,
    response_signing: Option<PendingSigningKey>,
    deadline: Arc<Mutex<Instant>>,
}

struct PendingSigningKey {
    session_key: Vec<u8>,
    dialect: crate::packet::negotiate::Smb2Dialect,
}

fn shared_deadline_value(deadline: &Arc<Mutex<Instant>>) -> Instant {
    *deadline
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

/// MS-SMB2 3.2.5.1.5: on a validated interim response the client SHOULD
/// extend the Request Expiration Timer. The shared deadline is re-read by
/// both the actor expiry sweep and the caller's wait loop.
fn extend_deadline(deadline: &Arc<Mutex<Instant>>, request_timeout: Duration) {
    let extended = Instant::now() + request_timeout;
    let mut current = deadline
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    if extended > *current {
        *current = extended;
    }
}

impl PendingRequest {
    fn deadline(&self) -> Instant {
        match self {
            Self::Single { deadline, .. } | Self::Compound { deadline, .. } => {
                shared_deadline_value(deadline)
            }
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum ResponseStateUpdate {
    None,
    SetSessionIdFromResponse,
    SetTreeIdFromResponse,
}

struct ActorState {
    next_message_id: u64,
    session_id: u64,
    tree_id: u32,
    credit_request: u16,
    available_credits: u16,
    signing_key: Option<SmbSigningKey>,
    encryption: Option<Smb3EncryptionContext>,
    preauth_integrity_hash: [u8; SMB311_PREAUTH_HASH_BYTES],
}

impl Default for ActorState {
    fn default() -> Self {
        Self {
            next_message_id: 0,
            session_id: 0,
            tree_id: 0,
            credit_request: TARGET_CREDITS,
            // SMB clients start with exactly one credit. The initial NEGOTIATE
            // asks the server for the remainder of the target window.
            available_credits: 1,
            signing_key: None,
            encryption: None,
            preauth_integrity_hash: smb311_initial_preauth_hash(),
        }
    }
}

impl SmbConnectionActor {
    pub fn spawn<T>(stream: T) -> Self
    where
        T: AsyncRead + AsyncWrite + Send + Unpin + 'static,
    {
        Self::spawn_with_transport(DirectTcpTransport::new(stream))
    }

    #[cfg(test)]
    fn spawn_with_timeout<T>(stream: T, request_timeout: Duration) -> Self
    where
        T: AsyncRead + AsyncWrite + Send + Unpin + 'static,
    {
        Self::spawn_with_config(
            stream,
            SmbActorConfig {
                request_timeout,
                ..Default::default()
            },
        )
    }

    #[cfg(test)]
    pub(crate) fn spawn_with_initial_credits<T>(stream: T, initial_credits: u16) -> Self
    where
        T: AsyncRead + AsyncWrite + Send + Unpin + 'static,
    {
        Self::spawn_configured(
            DirectTcpTransport::new(stream),
            SmbActorConfig::default(),
            initial_credits.max(1),
        )
    }

    pub fn spawn_with_config<T>(stream: T, config: SmbActorConfig) -> Self
    where
        T: AsyncRead + AsyncWrite + Send + Unpin + 'static,
    {
        Self::spawn_with_transport_config(DirectTcpTransport::new(stream), config)
    }

    pub fn spawn_with_transport<T>(transport: DirectTcpTransport<T>) -> Self
    where
        T: AsyncRead + AsyncWrite + Send + Unpin + 'static,
    {
        Self::spawn_with_transport_config(transport, SmbActorConfig::default())
    }

    pub fn spawn_with_transport_config<T>(
        transport: DirectTcpTransport<T>,
        config: SmbActorConfig,
    ) -> Self
    where
        T: AsyncRead + AsyncWrite + Send + Unpin + 'static,
    {
        Self::spawn_configured(transport, config, 1)
    }

    fn spawn_configured<T>(
        transport: DirectTcpTransport<T>,
        config: SmbActorConfig,
        initial_credits: u16,
    ) -> Self
    where
        T: AsyncRead + AsyncWrite + Send + Unpin + 'static,
    {
        let (sender, receiver) = mpsc::channel(config.queue_depth.get());
        let capacity = Arc::new(Semaphore::new(config.queue_depth.get()));
        let wake = Arc::new(Notify::new());
        let (shutdown, shutdown_rx) = watch::channel(false);
        let actor_wake = wake.clone();
        let actor_capacity = capacity.clone();
        tokio::spawn(async move {
            run_actor(
                transport,
                receiver,
                actor_wake,
                shutdown_rx,
                initial_credits,
                config,
            )
            .await;
            actor_capacity.close();
        });
        Self {
            sender,
            capacity,
            wake,
            shutdown,
            config,
        }
    }

    /// Invalidates this transport generation, even with stale sender clones.
    /// New calls are rejected immediately; blocked I/O and credit waits are woken.
    pub fn shutdown(&self) {
        self.shutdown.send_replace(true);
        self.capacity.close();
    }

    pub async fn request(
        &self,
        command: Smb2Command,
        body: impl Into<Vec<u8>>,
    ) -> Result<SmbResponse, SmbConnectionError> {
        self.request_with_credit_charge(command, body, 0).await
    }

    pub async fn request_with_credit_charge(
        &self,
        command: Smb2Command,
        body: impl Into<Vec<u8>>,
        credit_charge: u16,
    ) -> Result<SmbResponse, SmbConnectionError> {
        self.call(|response_tx| ActorCommand::Request {
            command,
            body: body.into(),
            credit_charge,
            header_tree_id: None,
            response_state_update: ResponseStateUpdate::None,
            response_tx,
            response_signing: None,
        })
        .await
    }

    /// Sends one command to the actor task and waits for its reply.
    async fn call<T>(
        &self,
        command: impl FnOnce(oneshot::Sender<Result<T, SmbConnectionError>>) -> ActorCommand,
    ) -> Result<T, SmbConnectionError> {
        let deadline = Arc::new(Mutex::new(Instant::now() + self.config.request_timeout));
        let (reply_tx, reply_rx) = oneshot::channel();
        let mut reply = ReplyWaiter {
            receiver: reply_rx,
            wake: self.wake.clone(),
        };
        // Admission and queueing are bounded by the initial deadline. Only a
        // validated interim response extends the shared deadline.
        timeout_at(shared_deadline_value(&deadline), async {
            if *self.shutdown.borrow() {
                return Err(SmbConnectionError::RequestQueueClosed);
            }
            let permit = self
                .capacity
                .clone()
                .acquire_owned()
                .await
                .map_err(|_| SmbConnectionError::RequestQueueClosed)?;
            self.sender
                .send(QueuedCommand {
                    command: command(reply_tx),
                    deadline: Arc::clone(&deadline),
                    _permit: permit,
                })
                .await
                .map_err(|_| SmbConnectionError::RequestQueueClosed)
        })
        .await
        .unwrap_or_else(|_| Err(self.config.timeout_error()))?;
        loop {
            let current_deadline = shared_deadline_value(&deadline);
            match timeout_at(current_deadline, &mut reply.receiver).await {
                Ok(Ok(result)) => return result,
                Ok(Err(_)) => {
                    return Err(if Instant::now() >= shared_deadline_value(&deadline) {
                        self.config.timeout_error()
                    } else {
                        SmbConnectionError::ResponseCanceled
                    });
                }
                Err(_) => {
                    if shared_deadline_value(&deadline) > Instant::now() {
                        continue;
                    }
                    return Err(self.config.timeout_error());
                }
            }
        }
    }

    pub async fn request_compound(
        &self,
        requests: Vec<SmbCompoundRequest>,
    ) -> Result<Vec<SmbResponse>, SmbConnectionError> {
        self.call(|response_tx| ActorCommand::Compound {
            requests,
            response_tx,
        })
        .await
    }

    pub(crate) async fn request_tree_connect(
        &self,
        body: impl Into<Vec<u8>>,
    ) -> Result<SmbResponse, SmbConnectionError> {
        self.call(|response_tx| ActorCommand::Request {
            command: Smb2Command::TreeConnect,
            body: body.into(),
            credit_charge: 0,
            header_tree_id: Some(0),
            response_state_update: ResponseStateUpdate::SetTreeIdFromResponse,
            response_tx,
            response_signing: None,
        })
        .await
    }

    /// Sends a SESSION_SETUP request. With `signing`, the signing key derived from that
    /// session key and dialect verifies the response, and is installed only on success.
    pub(crate) async fn request_session_setup(
        &self,
        body: impl Into<Vec<u8>>,
        signing: Option<(Vec<u8>, crate::packet::negotiate::Smb2Dialect)>,
    ) -> Result<SmbResponse, SmbConnectionError> {
        self.call(|response_tx| ActorCommand::Request {
            command: Smb2Command::SessionSetup,
            body: body.into(),
            credit_charge: 0,
            header_tree_id: None,
            response_state_update: ResponseStateUpdate::SetSessionIdFromResponse,
            response_tx,
            response_signing: signing.map(|(session_key, dialect)| PendingSigningKey {
                session_key,
                dialect,
            }),
        })
        .await
    }

    /// Sets the session and tree ids that real connections learn from responses.
    #[cfg(test)]
    pub(crate) async fn set_ids(
        &self,
        session_id: u64,
        tree_id: u32,
    ) -> Result<(), SmbConnectionError> {
        self.call(|ack_tx| ActorCommand::SetIds {
            session_id,
            tree_id,
            ack_tx,
        })
        .await
    }

    pub async fn set_signing_key(
        &self,
        signing_key: SmbSigningKey,
    ) -> Result<(), SmbConnectionError> {
        self.call(|ack_tx| ActorCommand::SetSigningKey {
            signing_key,
            ack_tx,
        })
        .await
    }

    pub async fn enable_encryption(
        &self,
        keys: Smb3EncryptionKeys,
    ) -> Result<(), SmbConnectionError> {
        let encryption = Smb3EncryptionContext::new(keys)?;
        self.call(|ack_tx| ActorCommand::EnableEncryption {
            encryption: Box::new(encryption),
            ack_tx,
        })
        .await
    }

    pub async fn state(&self) -> Result<SmbConnectionActorState, SmbConnectionError> {
        self.call(|response_tx| ActorCommand::Snapshot { response_tx })
            .await
    }
}

impl ActorCommand {
    fn is_closed(&self) -> bool {
        match self {
            Self::Request { response_tx, .. } => response_tx.is_closed(),
            Self::Compound { response_tx, .. } => response_tx.is_closed(),
            Self::Snapshot { response_tx } => response_tx.is_closed(),
            #[cfg(test)]
            Self::SetIds { ack_tx, .. } => ack_tx.is_closed(),
            Self::SetSigningKey { ack_tx, .. } | Self::EnableEncryption { ack_tx, .. } => {
                ack_tx.is_closed()
            }
        }
    }
}

async fn run_actor<T>(
    transport: DirectTcpTransport<T>,
    mut receiver: mpsc::Receiver<QueuedCommand>,
    wake: Arc<Notify>,
    mut shutdown: watch::Receiver<bool>,
    initial_credits: u16,
    config: SmbActorConfig,
) where
    T: AsyncRead + AsyncWrite + Unpin,
{
    let (mut reader, mut writer) = transport.split();
    let (packet_tx, mut packet_rx) = mpsc::channel(1);
    // A queue/deadline wake must never cancel a partial packet read.
    let read_packets = async {
        loop {
            let packet = reader.recv_packet().await;
            let failed = packet.is_err();
            if packet_tx.send(packet).await.is_err() {
                return;
            }
            if failed {
                std::future::pending::<()>().await;
            }
        }
    };
    let mut state = ActorState {
        available_credits: initial_credits,
        ..Default::default()
    };
    let mut pending = HashMap::new();
    let termination_error = tokio::select! {
        biased;
        _ = async { if !*shutdown.borrow_and_update() { let _ = shutdown.changed().await; } } => None,
        error = run_actor_loop(&mut writer, &mut receiver, &mut packet_rx, &wake, &mut state, &mut pending, config.request_timeout) => error,
        _ = read_packets => None,
    };
    close_pending(&mut pending, config, termination_error.as_ref());
}

async fn run_actor_loop<T>(
    transport: &mut DirectTcpTransport<T>,
    receiver: &mut mpsc::Receiver<QueuedCommand>,
    packets: &mut mpsc::Receiver<Result<Vec<u8>, crate::transport::SmbTransportError>>,
    wake: &Notify,
    state: &mut ActorState,
    pending: &mut HashMap<u64, PendingRequest>,
    request_timeout: Duration,
) -> Option<SmbConnectionError>
where
    T: AsyncWrite + Unpin,
{
    let mut deferred = VecDeque::<QueuedCommand>::new();
    let mut accepting = true;
    loop {
        let now = Instant::now();
        // An on-wire timeout leaves response/credit ownership uncertain. Retire
        // the generation rather than reusing it; unsent expiry below is harmless.
        if pending.values().any(|request| request.deadline() <= now) {
            return None;
        }
        deferred.retain(|queued| {
            shared_deadline_value(&queued.deadline) > now && !queued.command.is_closed()
        });
        if let Some(queued) =
            deferred.pop_front_if(|h| command_credit_charge(&h.command) <= state.available_credits)
        {
            // Partial writes cannot be retried safely: stop the generation on timeout.
            let sent = timeout_at(
                shared_deadline_value(&queued.deadline),
                handle_command(queued.command, queued.deadline, transport, state, pending),
            )
            .await;
            if !matches!(sent, Ok(Ok(()))) {
                return None;
            }
            continue;
        }
        if !accepting && deferred.is_empty() && pending.is_empty() {
            return None;
        }
        let deadline = deferred
            .iter()
            .map(|h| shared_deadline_value(&h.deadline))
            .chain(pending.values().map(PendingRequest::deadline))
            .min();
        tokio::select! {
            command = receiver.recv(), if accepting => {
                match command { Some(command) => deferred.push_back(command), None => accepting = false }
            }
            packet = packets.recv(), if !pending.is_empty() || !deferred.is_empty() => {
                match packet {
                    Some(Ok(packet)) => {
                        if let Err(error) = dispatch_response(packet, state, pending, request_timeout) {
                            return Some(error);
                        }
                    }
                    Some(Err(error)) => return Some(error.into()),
                    None => return None,
                }
            }
            _ = wake.notified() => {}
            _ = async { match deadline {
                Some(deadline) => sleep_until(deadline).await,
                None => std::future::pending::<()>().await,
            }} => {}
        }
    }
}

fn command_credit_charge(command: &ActorCommand) -> u16 {
    match command {
        ActorCommand::Request { credit_charge, .. } => (*credit_charge).max(1),
        ActorCommand::Compound { requests, .. } => requests
            .iter()
            .map(|request| request.credit_charge.max(1))
            .fold(0u16, u16::saturating_add)
            .max(1),
        _ => 0,
    }
}

async fn handle_command<T>(
    command: ActorCommand,
    deadline: Arc<Mutex<Instant>>,
    transport: &mut DirectTcpTransport<T>,
    state: &mut ActorState,
    pending: &mut HashMap<u64, PendingRequest>,
) -> Result<(), SmbConnectionError>
where
    T: AsyncWrite + Unpin,
{
    match command {
        ActorCommand::Request {
            command,
            body,
            credit_charge,
            header_tree_id,
            response_state_update,
            response_tx,
            response_signing,
        } => {
            send_request(
                transport,
                state,
                pending,
                OutboundRequest {
                    command,
                    body,
                    credit_charge,
                    header_tree_id,
                    response_state_update,
                    response_tx,
                    response_signing,
                    deadline,
                },
            )
            .await
        }
        ActorCommand::Compound {
            requests,
            response_tx,
        } => {
            send_compound_request(transport, state, pending, requests, response_tx, deadline).await
        }
        #[cfg(test)]
        ActorCommand::SetIds {
            session_id,
            tree_id,
            ack_tx,
        } => {
            state.session_id = session_id;
            state.tree_id = tree_id;
            send_ack(ack_tx);
            Ok(())
        }
        ActorCommand::SetSigningKey {
            signing_key,
            ack_tx,
        } => {
            state.signing_key = Some(signing_key);
            send_ack(ack_tx);
            Ok(())
        }
        ActorCommand::EnableEncryption { encryption, ack_tx } => {
            state.encryption = Some(*encryption);
            send_ack(ack_tx);
            Ok(())
        }
        ActorCommand::Snapshot { response_tx } => {
            let _ = response_tx.send(Ok(state.snapshot()));
            Ok(())
        }
    }
}

async fn send_request<T>(
    transport: &mut DirectTcpTransport<T>,
    state: &mut ActorState,
    pending: &mut HashMap<u64, PendingRequest>,
    request: OutboundRequest,
) -> Result<(), SmbConnectionError>
where
    T: AsyncWrite + Unpin,
{
    let message_id = state.reserve_message_id(request.credit_charge);
    let charged = request.credit_charge.max(1);
    state.available_credits = state.available_credits.saturating_sub(charged);
    // Authentication requests use only an established key. Derive a separate
    // response key after hashing this request; a continuation must not activate it.
    let packet = match encode_request_packet(
        request.command,
        message_id,
        state,
        &request.body,
        request.credit_charge,
        request.header_tree_id,
        None,
    ) {
        Ok(packet) => packet,
        Err(error) => {
            state.available_credits = state.available_credits.saturating_add(charged);
            let _ = request.response_tx.send(Err(error));
            return Ok(());
        }
    };
    let wire_packet = if let Some(encryption) = &mut state.encryption {
        encryption.encrypt(state.session_id, &packet)?
    } else {
        packet
    };
    match transport.send_packet(&wire_packet).await {
        Ok(()) => {
            state.update_preauth_hash(request.command, &wire_packet);
            let signing_key = request
                .response_signing
                .map(|pending_key| {
                    derive_smb2_signing_key(
                        &pending_key.session_key,
                        pending_key.dialect,
                        &state.preauth_integrity_hash,
                    )
                })
                .transpose()?;
            pending.insert(
                message_id,
                PendingRequest::Single {
                    command: request.command,
                    response_state_update: request.response_state_update,
                    response_tx: request.response_tx,
                    signing_key,
                    async_id: None,
                    deadline: request.deadline,
                },
            );
            Ok(())
        }
        Err(error) => {
            let reason = error.to_string();
            let _ = request
                .response_tx
                .send(Err(SmbConnectionError::Transport(error)));
            Err(SmbConnectionError::ActorStopped { reason })
        }
    }
}

async fn send_compound_request<T>(
    transport: &mut DirectTcpTransport<T>,
    state: &mut ActorState,
    pending: &mut HashMap<u64, PendingRequest>,
    requests: Vec<SmbCompoundRequest>,
    response_tx: oneshot::Sender<CompoundResponseResult>,
    deadline: Arc<Mutex<Instant>>,
) -> Result<(), SmbConnectionError>
where
    T: AsyncWrite + Unpin,
{
    if requests.is_empty() {
        let _ = response_tx.send(Err(crate::SmbClientError::EmptyCompoundRequest.into()));
        return Ok(());
    }
    let related_style = requests.get(1).is_some_and(|request| request.related);
    if requests[0].related
        || requests
            .iter()
            .skip(1)
            .any(|request| request.related != related_style)
    {
        let _ = response_tx.send(Err(crate::SmbClientError::MixedCompoundRequestStyles.into()));
        return Ok(());
    }

    let total_charge = requests
        .iter()
        .map(|request| request.credit_charge.max(1))
        .fold(0u16, u16::saturating_add);
    state.available_credits = state.available_credits.saturating_sub(total_charge);
    let message_ids = requests
        .iter()
        .map(|request| state.reserve_message_id(request.credit_charge))
        .collect::<Vec<_>>();
    let packet = match encode_compound_request_packet(&requests, &message_ids, state) {
        Ok(packet) => packet,
        Err(error) => {
            state.available_credits = state.available_credits.saturating_add(total_charge);
            let _ = response_tx.send(Err(error));
            return Ok(());
        }
    };
    let wire_packet = if let Some(encryption) = &mut state.encryption {
        encryption.encrypt(state.session_id, &packet)?
    } else {
        packet
    };
    match transport.send_packet(&wire_packet).await {
        Ok(()) => {
            let shared = Arc::new(Mutex::new(PendingCompound {
                responses: vec![None; requests.len()],
                response_tx: Some(response_tx),
            }));
            for (index, (request, message_id)) in requests.iter().zip(message_ids).enumerate() {
                pending.insert(
                    message_id,
                    PendingRequest::Compound {
                        command: request.command,
                        index,
                        shared: Arc::clone(&shared),
                        async_id: None,
                        deadline: Arc::clone(&deadline),
                    },
                );
            }
            Ok(())
        }
        Err(error) => {
            let reason = error.to_string();
            let _ = response_tx.send(Err(SmbConnectionError::Transport(error)));
            Err(SmbConnectionError::ActorStopped { reason })
        }
    }
}

fn encode_compound_request_packet(
    requests: &[SmbCompoundRequest],
    message_ids: &[u64],
    state: &ActorState,
) -> Result<Vec<u8>, SmbConnectionError> {
    let mut packet = Vec::new();
    for (index, (request, message_id)) in requests.iter().zip(message_ids).enumerate() {
        let is_last = index + 1 == requests.len();
        let unpadded_len = SMB2_HEADER_BYTES + request.body.len();
        let segment_len = if is_last {
            unpadded_len
        } else {
            unpadded_len.checked_add(7).ok_or(
                crate::SmbClientError::InvalidCompoundNextCommand {
                    offset: unpadded_len,
                    remaining: usize::MAX,
                },
            )? & !7
        };
        let next_command = if is_last {
            0
        } else {
            u32::try_from(segment_len).map_err(|_| crate::SmbClientError::FieldTooLarge {
                field: "compound.next_command",
                length: segment_len,
                max: u32::MAX as usize,
            })?
        };
        let mut header = Smb2Header::new(request.command, *message_id);
        header.credit_charge = request.credit_charge;
        header.credit_request_response = credit_request_for_state(state);
        header.next_command = next_command;
        if request.related && index > 0 {
            header.flags |= SMB2_FLAGS_RELATED_OPERATIONS;
            header.session_id = u64::MAX;
            header.tree_id = u32::MAX;
        } else {
            header.session_id = state.session_id;
            header.tree_id = state.tree_id;
        }
        if state.signing_key.is_some() && state.encryption.is_none() {
            header.flags |= SMB2_FLAGS_SIGNED;
        }

        let segment_start = packet.len();
        packet.extend_from_slice(&header.encode());
        packet.extend_from_slice(&request.body);
        packet.resize(segment_start + segment_len, 0);
        if state.encryption.is_none() {
            if let Some(signing_key) = &state.signing_key {
                signing_key.sign_packet(&mut packet[segment_start..segment_start + segment_len])?;
            }
        }
    }
    Ok(packet)
}

fn encode_request_packet(
    command: Smb2Command,
    message_id: u64,
    state: &ActorState,
    body: &[u8],
    credit_charge: u16,
    header_tree_id: Option<u32>,
    signing_key_override: Option<&SmbSigningKey>,
) -> Result<Vec<u8>, SmbConnectionError> {
    let mut header = Smb2Header::new(command, message_id);
    header.credit_charge = credit_charge;
    header.credit_request_response = credit_request_for_state(state);
    header.session_id = state.session_id;
    header.tree_id = header_tree_id.unwrap_or(state.tree_id);
    let signing_key = signing_key_override.or(state.signing_key.as_ref());
    if signing_key.is_some() && state.encryption.is_none() {
        header.flags |= SMB2_FLAGS_SIGNED;
    }

    let mut packet = Vec::with_capacity(SMB2_HEADER_BYTES + body.len());
    packet.extend_from_slice(&header.encode());
    packet.extend_from_slice(body);
    if state.encryption.is_none() {
        if let Some(signing_key) = signing_key {
            signing_key.sign_packet(&mut packet)?;
        }
    }
    Ok(packet)
}

fn dispatch_response(
    response_packet: Vec<u8>,
    state: &mut ActorState,
    pending: &mut HashMap<u64, PendingRequest>,
    request_timeout: Duration,
) -> Result<(), SmbConnectionError> {
    let response_packet = match &state.encryption {
        Some(encryption) if is_smb3_transform(&response_packet) => {
            encryption.decrypt(state.session_id, &response_packet)?
        }
        Some(_) => return Err(crate::SmbClientError::ExpectedEncryptedTransform.into()),
        None => response_packet,
    };
    let responses = decode_compound_response_segments(&response_packet)?;
    // MS-SMB2 3.3.4.2: an interim STATUS_PENDING response carries NextCommand
    // 0 only when it is not part of a compounded response; inside a compounded
    // response NextCommand chains per 3.3.4.1.3. Compounding structure is
    // already validated by decode, so async handling below is per segment and
    // must not reject compounded or standalone interims by NextCommand.
    let mut granted_credits = 0u16;
    for decoded in responses {
        let DecodedSmbResponse {
            response,
            wire_packet,
        } = decoded;
        let message_id = response.header.message_id;
        let Some(pending_request) = pending.remove(&message_id) else {
            return Err(SmbConnectionError::UnexpectedMessageId { actual: message_id });
        };
        match pending_request {
            PendingRequest::Single {
                command,
                response_state_update,
                response_tx,
                signing_key,
                async_id,
                deadline,
            } => {
                // MS-SMB2 3.2.5.1.3: signature validation MUST be skipped for an
                // interim STATUS_PENDING response. The request stays pending and
                // the final response is correlated by AsyncId. This holds for a
                // standalone interim and for an interim segment inside a
                // compounded response (MS-SMB2 3.3.4.2).
                if response.header.status() == SmbNtStatus::PENDING {
                    match validate_async_interim(
                        &response.header,
                        &response.body,
                        command,
                        message_id,
                        async_id,
                    ) {
                        Ok(interim_async_id) => {
                            extend_deadline(&deadline, request_timeout);
                            granted_credits = granted_credits
                                .saturating_add(response.header.credit_request_response);
                            pending.insert(
                                message_id,
                                PendingRequest::Single {
                                    command,
                                    response_state_update,
                                    response_tx,
                                    signing_key,
                                    async_id: Some(interim_async_id),
                                    deadline,
                                },
                            );
                        }
                        Err(error) => {
                            let _ = response_tx.send(Err(error));
                        }
                    }
                    continue;
                }
                if let Some(expected_async_id) = async_id {
                    if let Err(error) = validate_async_final(&response.header, expected_async_id) {
                        let _ = response_tx.send(Err(error));
                        continue;
                    }
                } else if response.header.is_async() {
                    let _ = response_tx.send(Err(SmbConnectionError::MalformedAsyncResponse {
                        reason: "unsolicited async response without interim",
                    }));
                    continue;
                }
                let response_credits = response.header.credit_request_response;
                let result = validate_response_segment(
                    wire_packet,
                    &response.header,
                    command,
                    message_id,
                    state,
                    signing_key.as_ref(),
                )
                .map(|()| {
                    if response.header.status().is_success() {
                        if let Some(key) = signing_key {
                            state.signing_key = Some(key);
                        }
                    }
                    state.update_preauth_response(command, response.header.status(), wire_packet);
                    // The async header replaces the sync tree slot with the high
                    // half of AsyncId, so a tree update from an async final
                    // would corrupt state. Async TreeConnect is not used; keep
                    // the session update (its offset is unchanged) and skip the
                    // tree update.
                    let effective_update = if response.header.is_async()
                        && response_state_update == ResponseStateUpdate::SetTreeIdFromResponse
                    {
                        ResponseStateUpdate::None
                    } else {
                        response_state_update
                    };
                    apply_response_state_update(state, &response.header, effective_update);
                    response
                });
                if result.is_ok() {
                    granted_credits = granted_credits.saturating_add(response_credits);
                }
                let _ = response_tx.send(result);
            }
            PendingRequest::Compound {
                command,
                index,
                shared,
                async_id,
                deadline,
            } => {
                // MS-SMB2 3.3.4.2: an interim may arrive as a segment of a
                // compounded response or as a standalone packet for one member
                // of a compound request. Signature validation is skipped only
                // for a validated interim; every final is signature-validated.
                if response.header.status() == SmbNtStatus::PENDING {
                    match validate_async_interim(
                        &response.header,
                        &response.body,
                        command,
                        message_id,
                        async_id,
                    ) {
                        Ok(interim_async_id) => {
                            extend_deadline(&deadline, request_timeout);
                            granted_credits = granted_credits
                                .saturating_add(response.header.credit_request_response);
                            pending.insert(
                                message_id,
                                PendingRequest::Compound {
                                    command,
                                    index,
                                    shared,
                                    async_id: Some(interim_async_id),
                                    deadline,
                                },
                            );
                        }
                        Err(error) => {
                            // Fail-closed: report the specific validation
                            // failure and retire the transport generation
                            // without granting credits for this packet.
                            // A malformed compound interim must not be
                            // trusted for further requests on this
                            // connection (pre-change compound validation
                            // was fatal via dispatch_response).
                            return Err(fail_compound_fatal(&shared, error));
                        }
                    }
                    continue;
                }
                if let Some(expected_async_id) = async_id {
                    if let Err(error) = validate_async_final(&response.header, expected_async_id) {
                        return Err(fail_compound_fatal(&shared, error));
                    }
                } else if response.header.is_async() {
                    return Err(fail_compound_fatal(
                        &shared,
                        SmbConnectionError::MalformedAsyncResponse {
                            reason: "unsolicited async response without interim",
                        },
                    ));
                }
                let response_credits = response.header.credit_request_response;
                match validate_response_segment(
                    wire_packet,
                    &response.header,
                    command,
                    message_id,
                    state,
                    None,
                ) {
                    Ok(()) => {
                        granted_credits = granted_credits.saturating_add(response_credits);
                        let completed = {
                            let mut compound =
                                shared.lock().unwrap_or_else(|error| error.into_inner());
                            compound.responses[index] = Some(response);
                            if compound.responses.iter().all(Option::is_some) {
                                let responses = compound
                                    .responses
                                    .iter_mut()
                                    .map(|response| response.take().expect("all responses present"))
                                    .collect::<Vec<_>>();
                                compound
                                    .response_tx
                                    .take()
                                    .map(|response_tx| (response_tx, responses))
                            } else {
                                None
                            }
                        };
                        if let Some((response_tx, responses)) = completed {
                            let _ = response_tx.send(Ok(responses));
                        }
                    }
                    Err(error) => {
                        // Fail-closed: an invalid compound final signature
                        // (unsigned, bad signature, identity mismatch) must
                        // retire the generation without granting credits,
                        // consistent with pre-change compound validation.
                        return Err(fail_compound_fatal(&shared, error));
                    }
                }
            }
        }
    }
    state.available_credits = state.available_credits.saturating_add(granted_credits);
    Ok(())
}

fn fail_compound(shared: &Arc<Mutex<PendingCompound>>, error: SmbConnectionError) {
    // Fail the whole compound without granting credits for the invalid
    // segment. The caller observes the specific error; the fatal wrapper
    // below additionally retires the actor generation.
    if let Some(response_tx) = shared
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .response_tx
        .take()
    {
        let _ = response_tx.send(Err(error));
    }
}

fn fail_compound_fatal(
    shared: &Arc<Mutex<PendingCompound>>,
    error: SmbConnectionError,
) -> SmbConnectionError {
    // Report the specific validation failure to the compound caller, then
    // retire the transport generation fail-closed: no credits for this
    // packet are applied (dispatch returns before granting) and no further
    // request is trusted on this connection. The dispatch error carries the
    // specific failure as its reason for diagnostics.
    let reason = error.to_string();
    fail_compound(shared, error);
    SmbConnectionError::ActorStopped { reason }
}

fn validate_async_interim(
    header: &Smb2Header,
    body: &[u8],
    expected_command: Smb2Command,
    expected_message_id: u64,
    existing_async_id: Option<u64>,
) -> Result<u64, SmbConnectionError> {
    validate_response_identity(header, expected_command, expected_message_id)?;
    if !header.is_async() {
        return Err(SmbConnectionError::MalformedAsyncResponse {
            reason: "interim response without SMB2_FLAGS_ASYNC_COMMAND",
        });
    }
    if !header.is_server_to_redir() {
        return Err(SmbConnectionError::MalformedAsyncResponse {
            reason: "interim response without SMB2_FLAGS_SERVER_TO_REDIR",
        });
    }
    // NextCommand is compounding structure (MS-SMB2 3.3.4.1.3 / 3.3.4.2), not
    // async state: decode already validates chaining, so no check here.
    let async_id = header.async_id();
    if async_id == 0 {
        return Err(SmbConnectionError::MalformedAsyncResponse {
            reason: "interim response with zero async id",
        });
    }
    if let Some(expected) = existing_async_id {
        if async_id != expected {
            return Err(SmbConnectionError::AsyncIdMismatch {
                expected,
                actual: async_id,
            });
        }
    }
    validate_interim_error_body(body)?;
    Ok(async_id)
}

fn validate_interim_error_body(body: &[u8]) -> Result<(), SmbConnectionError> {
    // MS-SMB2 3.3.4.2 appends an empty SMB2 ERROR Response to the interim.
    // MS-SMB2 2.2.2 defines it as StructureSize (u16 == 9), ErrorContextCount
    // (u8 == 0 outside 3.1.1), Reserved (u8, ignored by clients), ByteCount
    // (u32 == 0): exactly 8 bytes with no variable part.
    if body.len() != 8 {
        return Err(SmbConnectionError::MalformedAsyncResponse {
            reason: "interim response with malformed error body",
        });
    }
    if u16::from_le_bytes([body[0], body[1]]) != 9 {
        return Err(SmbConnectionError::MalformedAsyncResponse {
            reason: "interim response with malformed error body",
        });
    }
    if body[2] != 0 {
        return Err(SmbConnectionError::MalformedAsyncResponse {
            reason: "interim response with malformed error body",
        });
    }
    // body[3] is Reserved and must be ignored by clients.
    if u32::from_le_bytes([body[4], body[5], body[6], body[7]]) != 0 {
        return Err(SmbConnectionError::MalformedAsyncResponse {
            reason: "interim response with malformed error body",
        });
    }
    Ok(())
}

fn validate_async_final(
    header: &Smb2Header,
    expected_async_id: u64,
) -> Result<(), SmbConnectionError> {
    if !header.is_async() {
        return Err(SmbConnectionError::MalformedAsyncResponse {
            reason: "async final response without SMB2_FLAGS_ASYNC_COMMAND",
        });
    }
    if !header.is_server_to_redir() {
        return Err(SmbConnectionError::MalformedAsyncResponse {
            reason: "async final response without SMB2_FLAGS_SERVER_TO_REDIR",
        });
    }
    // NextCommand is compounding structure, already validated by decode.
    let actual_async_id = header.async_id();
    if actual_async_id == 0 {
        return Err(SmbConnectionError::MalformedAsyncResponse {
            reason: "async final response with zero async id",
        });
    }
    if actual_async_id != expected_async_id {
        return Err(SmbConnectionError::AsyncIdMismatch {
            expected: expected_async_id,
            actual: actual_async_id,
        });
    }
    Ok(())
}

fn credit_request_for_state(state: &ActorState) -> u16 {
    state
        .credit_request
        .saturating_sub(state.available_credits)
        .max(1)
}

pub fn decode_compound_responses(packet: &[u8]) -> Result<Vec<SmbResponse>, SmbConnectionError> {
    Ok(decode_compound_response_segments(packet)?
        .into_iter()
        .map(|decoded| decoded.response)
        .collect())
}

struct DecodedSmbResponse<'a> {
    response: SmbResponse,
    wire_packet: &'a [u8],
}

fn decode_compound_response_segments(
    packet: &[u8],
) -> Result<Vec<DecodedSmbResponse<'_>>, SmbConnectionError> {
    let mut responses = Vec::new();
    let mut offset = 0usize;
    loop {
        let remaining = packet.len().saturating_sub(offset);
        if remaining < SMB2_HEADER_BYTES {
            return Err(crate::SmbClientError::ShortFrame {
                expected: offset + SMB2_HEADER_BYTES,
                actual: packet.len(),
            }
            .into());
        }
        let header = Smb2Header::decode(&packet[offset..])?;
        let next_command = header.next_command as usize;
        let segment_end = if next_command == 0 {
            packet.len()
        } else {
            if next_command < SMB2_HEADER_BYTES
                || !next_command.is_multiple_of(8)
                || next_command > remaining
            {
                return Err(crate::SmbClientError::InvalidCompoundNextCommand {
                    offset: next_command,
                    remaining,
                }
                .into());
            }
            offset + next_command
        };
        responses.push(DecodedSmbResponse {
            response: SmbResponse {
                header,
                body: packet[offset + SMB2_HEADER_BYTES..segment_end].to_vec(),
            },
            wire_packet: &packet[offset..segment_end],
        });
        if next_command == 0 {
            break;
        }
        offset = segment_end;
    }
    Ok(responses)
}

fn apply_response_state_update(
    state: &mut ActorState,
    response_header: &Smb2Header,
    update: ResponseStateUpdate,
) {
    match update {
        ResponseStateUpdate::None => {}
        ResponseStateUpdate::SetSessionIdFromResponse => {
            if response_header.session_id != 0 {
                state.session_id = response_header.session_id;
            }
        }
        ResponseStateUpdate::SetTreeIdFromResponse => {
            state.tree_id = response_header.tree_id;
        }
    }
}

fn validate_response_segment(
    response_packet: &[u8],
    response_header: &Smb2Header,
    expected_command: Smb2Command,
    expected_message_id: u64,
    state: &ActorState,
    pending_signing_key: Option<&SmbSigningKey>,
) -> Result<(), SmbConnectionError> {
    validate_response_identity(response_header, expected_command, expected_message_id)?;
    if state.encryption.is_none() {
        let response_signed = response_header.flags & SMB2_FLAGS_SIGNED != 0;
        // An incomplete initial authentication has no established SMB signing key.
        // If the server does sign its continuation, it must use this request's key.
        if expected_command == Smb2Command::SessionSetup
            && response_header.status() == SmbNtStatus::MORE_PROCESSING_REQUIRED
            && state.signing_key.is_none()
            && !response_signed
        {
            return Ok(());
        }
        let Some(signing_key) = pending_signing_key.or(state.signing_key.as_ref()) else {
            if response_signed && expected_command == Smb2Command::SessionSetup {
                return Err(SmbConnectionError::SignatureVerificationFailed {
                    command: response_header.command,
                    status: response_header.status().0,
                });
            }
            return Ok(());
        };
        let response_signed = response_header.flags & SMB2_FLAGS_SIGNED == SMB2_FLAGS_SIGNED;
        if !response_signed {
            return Err(SmbConnectionError::UnsignedResponse {
                command: expected_command,
                status: response_header.status().0,
            });
        }
        if !signing_key.verify_packet(response_packet)? {
            return Err(SmbConnectionError::SignatureVerificationFailed {
                command: response_header.command,
                status: response_header.status().0,
            });
        }
    }
    Ok(())
}

fn validate_response_identity(
    response_header: &Smb2Header,
    expected_command: Smb2Command,
    expected_message_id: u64,
) -> Result<(), SmbConnectionError> {
    if response_header.command != expected_command {
        return Err(SmbConnectionError::CommandMismatch {
            expected: expected_command,
            actual: response_header.command,
        });
    }
    if response_header.message_id != expected_message_id {
        return Err(SmbConnectionError::MessageIdMismatch {
            expected: expected_message_id,
            actual: response_header.message_id,
        });
    }
    Ok(())
}

fn close_pending(
    pending: &mut HashMap<u64, PendingRequest>,
    config: SmbActorConfig,
    termination_error: Option<&SmbConnectionError>,
) {
    let now = Instant::now();
    for (_, request) in pending.drain() {
        let error = if request.deadline() <= now {
            config.timeout_error()
        } else {
            SmbConnectionError::ActorStopped {
                reason: termination_error
                    .map(ToString::to_string)
                    .unwrap_or_else(|| "transport generation stopped".into()),
            }
        };
        match request {
            PendingRequest::Single { response_tx, .. } => {
                let _ = response_tx.send(Err(error));
            }
            PendingRequest::Compound { shared, .. } => {
                let response_tx = shared
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner())
                    .response_tx
                    .take();
                if let Some(response_tx) = response_tx {
                    let _ = response_tx.send(Err(error));
                }
            }
        }
    }
}

fn send_ack(ack_tx: oneshot::Sender<Result<(), SmbConnectionError>>) {
    let _ = ack_tx.send(Ok(()));
}

impl ActorState {
    fn reserve_message_id(&mut self, credit_charge: u16) -> u64 {
        let message_id = self.next_message_id;
        self.next_message_id = self
            .next_message_id
            .saturating_add(u64::from(credit_charge.max(1)));
        message_id
    }

    fn snapshot(&self) -> SmbConnectionActorState {
        SmbConnectionActorState {
            next_message_id: self.next_message_id,
            session_id: self.session_id,
            tree_id: self.tree_id,
            credit_request: self.credit_request,
            available_credits: self.available_credits,
            preauth_integrity_hash: self.preauth_integrity_hash,
            encryption_enabled: self.encryption.is_some(),
        }
    }

    fn update_preauth_hash(&mut self, command: Smb2Command, packet: &[u8]) {
        if tracks_preauth(command) {
            self.preauth_integrity_hash =
                smb311_update_preauth_hash(&self.preauth_integrity_hash, packet);
        }
    }

    fn update_preauth_response(
        &mut self,
        command: Smb2Command,
        status: crate::packet::header::SmbNtStatus,
        packet: &[u8],
    ) {
        if tracks_preauth(command) && !(command == Smb2Command::SessionSetup && status.is_success())
        {
            self.preauth_integrity_hash =
                smb311_update_preauth_hash(&self.preauth_integrity_hash, packet);
        }
    }
}

fn tracks_preauth(command: Smb2Command) -> bool {
    matches!(command, Smb2Command::Negotiate | Smb2Command::SessionSetup)
}

#[cfg(test)]
mod tests;
