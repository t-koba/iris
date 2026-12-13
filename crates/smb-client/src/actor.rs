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
mod tests {
    // Poll once to establish queue order without sleeps or task scheduling assumptions.
    async fn poll_pending<F: std::future::Future>(future: std::pin::Pin<&mut F>) {
        let mut future = future;
        std::future::poll_fn(|cx| {
            assert!(future.as_mut().poll(cx).is_pending());
            std::task::Poll::Ready(())
        })
        .await;
    }

    #[tokio::test]
    async fn actor_expired_credit_starved_head_releases_live_close() {
        let (client, server) = duplex(4096);
        let actor = SmbConnectionActor::spawn_with_timeout(client, Duration::from_millis(20));
        let mut blocked = Box::pin(actor.request_with_credit_charge(Smb2Command::Read, vec![], 2));
        poll_pending(blocked.as_mut()).await;
        let mut longer = actor.clone();
        longer.config.request_timeout = Duration::from_secs(2);
        let mut close = Box::pin(longer.request(Smb2Command::Close, vec![]));
        poll_pending(close.as_mut()).await;
        let mut transport = DirectTcpTransport::new(server);
        let packet = tokio::time::timeout(Duration::from_secs(1), transport.recv_packet())
            .await
            .unwrap()
            .unwrap();
        let header = Smb2Header::decode(&packet).unwrap();
        assert_eq!(header.command, Smb2Command::Close);
        assert_eq!(header.message_id, 0); // expired READ never reached the wire
        assert!(matches!(
            blocked.await,
            Err(SmbConnectionError::RequestTimedOut { .. })
        ));
        transport
            .send_packet(&response_packet(
                Smb2Header::new(Smb2Command::Close, header.message_id),
                b"closed",
            ))
            .await
            .unwrap();
        assert_eq!(close.await.unwrap().body, b"closed");
        actor.shutdown();
    }

    #[tokio::test]
    async fn actor_cancellation_discards_head_and_preserves_live_fifo() {
        tokio::time::timeout(Duration::from_secs(2), async {
            let (client, server) = duplex(4096);
            let actor = SmbConnectionActor::spawn(client);
            let mut blocked =
                Box::pin(actor.request_with_credit_charge(Smb2Command::Read, vec![], 2));
            poll_pending(blocked.as_mut()).await;
            let mut first = Box::pin(actor.request(Smb2Command::Echo, b"first".to_vec()));
            poll_pending(first.as_mut()).await;
            let mut cancelled = Box::pin(actor.request_compound(vec![SmbCompoundRequest {
                command: Smb2Command::Read,
                body: vec![],
                credit_charge: 2,
                related: false,
            }]));
            poll_pending(cancelled.as_mut()).await;
            let mut close = Box::pin(actor.request(Smb2Command::Close, vec![]));
            poll_pending(close.as_mut()).await;
            drop(cancelled);
            drop(blocked);
            let mut transport = DirectTcpTransport::new(server);
            for command in [Smb2Command::Echo, Smb2Command::Close] {
                let packet = transport.recv_packet().await.unwrap();
                let header = Smb2Header::decode(&packet).unwrap();
                assert_eq!(header.command, command);
                transport
                    .send_packet(&response_packet(
                        Smb2Header::new(command, header.message_id),
                        b"ok",
                    ))
                    .await
                    .unwrap();
            }
            first.await.unwrap();
            close.await.unwrap();
            actor.shutdown();
        })
        .await
        .unwrap();
    }

    #[tokio::test]
    async fn actor_queue_bound_includes_deferred_and_admission_wait_times_out() {
        let (client, _server) = duplex(4096);
        let actor = SmbConnectionActor::spawn_with_config(
            client,
            SmbActorConfig {
                queue_depth: NonZeroUsize::new(2).unwrap(),
                ..Default::default()
            },
        );
        let mut head = Box::pin(actor.request_with_credit_charge(Smb2Command::Read, vec![], 2));
        poll_pending(head.as_mut()).await;
        let mut cancelled =
            Box::pin(actor.request_with_credit_charge(Smb2Command::Read, vec![], 2));
        poll_pending(cancelled.as_mut()).await;
        let mut short = actor.clone();
        short.config.request_timeout = Duration::from_millis(20);
        assert!(matches!(
            short.request(Smb2Command::Close, vec![]).await,
            Err(SmbConnectionError::RequestTimedOut { .. })
        ));
        // mpsc has been drained, but its two deferred commands still own capacity.
        assert_eq!(actor.capacity.available_permits(), 0);
        drop(cancelled);
        tokio::time::timeout(Duration::from_secs(1), async {
            while actor.capacity.available_permits() == 0 {
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap();
        // A cancelled non-head command releases capacity without waiting for the head.
        assert_eq!(actor.capacity.available_permits(), 1);
        drop(head);
        actor.shutdown();
    }

    #[tokio::test]
    async fn actor_shutdown_tears_down_with_stale_clones_and_waiters() {
        tokio::time::timeout(Duration::from_secs(2), async {
            let (client, server) = duplex(4096);
            let actor = SmbConnectionActor::spawn_with_config(
                client,
                SmbActorConfig {
                    queue_depth: NonZeroUsize::new(1).unwrap(),
                    ..Default::default()
                },
            );
            let stale = actor.clone();
            let mut pending = Box::pin(stale.request(Smb2Command::Echo, vec![]));
            poll_pending(pending.as_mut()).await;
            let mut transport = DirectTcpTransport::new(server);
            transport.recv_packet().await.unwrap();
            let mut deferred =
                Box::pin(stale.request_with_credit_charge(Smb2Command::Read, vec![], 2));
            poll_pending(deferred.as_mut()).await;
            let mut waiting = Box::pin(stale.state());
            poll_pending(waiting.as_mut()).await;
            actor.shutdown();
            assert!(transport.recv_packet().await.is_err());
            assert!(matches!(
                pending.await,
                Err(SmbConnectionError::ActorStopped { reason })
                    if reason == "transport generation stopped"
            ));
            assert!(deferred.await.is_err());
            assert!(waiting.await.is_err());
            assert!(matches!(
                stale.request(Smb2Command::Close, vec![]).await,
                Err(SmbConnectionError::RequestQueueClosed)
            ));
        })
        .await
        .unwrap();
    }

    #[tokio::test]
    async fn actor_preserves_partial_response_across_command_wakeups() {
        use tokio::io::AsyncWriteExt;
        tokio::time::timeout(Duration::from_secs(2), async {
            let (client, server) = duplex(4);
            let actor = SmbConnectionActor::spawn(client);
            let mut request = Box::pin(actor.request(Smb2Command::Echo, vec![]));
            poll_pending(request.as_mut()).await;
            let (partial_tx, partial_rx) = oneshot::channel();
            let (resume_tx, resume_rx) = oneshot::channel();
            let server = tokio::spawn(async move {
                let mut transport = DirectTcpTransport::new(server);
                let request = transport.recv_packet().await.unwrap();
                let header = Smb2Header::decode(&request).unwrap();
                let packet = response_packet(
                    Smb2Header::new(Smb2Command::Echo, header.message_id),
                    b"complete",
                );
                let framing = crate::netbios::encode_direct_tcp_header(packet.len()).unwrap();
                let bytes = [framing.as_slice(), packet.as_slice()].concat();
                let mut stream = transport.into_inner();
                // Five bytes into a four-byte duplex guarantees a partial read.
                stream.write_all(&bytes[..5]).await.unwrap();
                partial_tx.send(()).unwrap();
                resume_rx.await.unwrap();
                stream.write_all(&bytes[5..]).await.unwrap();
            });
            partial_rx.await.unwrap();
            actor.state().await.unwrap();
            resume_tx.send(()).unwrap();
            assert_eq!(request.await.unwrap().body, b"complete");
            server.await.unwrap();
            actor.shutdown();
        })
        .await
        .unwrap();
    }

    #[tokio::test]
    async fn actor_shutdown_interrupts_blocked_transport_write() {
        use tokio::io::AsyncReadExt;
        tokio::time::timeout(Duration::from_secs(2), async {
            let (client, mut server) = duplex(4);
            let actor = SmbConnectionActor::spawn(client);
            let stale = actor.clone();
            let mut request = Box::pin(stale.request(Smb2Command::Echo, vec![0; 128]));
            poll_pending(request.as_mut()).await;
            // Reading the framing header proves the actor is inside send_packet.
            let mut header = [0; 4];
            server.read_exact(&mut header).await.unwrap();
            actor.shutdown();
            let mut remaining = Vec::new();
            server.read_to_end(&mut remaining).await.unwrap();
            assert!(remaining.len() < SMB2_HEADER_BYTES + 128);
            assert!(request.await.is_err());
        })
        .await
        .unwrap();
    }

    #[test]
    fn pending_auth_key_verifies_only_status_qualified_setup_responses() {
        let mut state = ActorState::default();
        let key = SmbSigningKey::hmac_sha256([0x35; 16]);
        let mut header = Smb2Header::new(Smb2Command::SessionSetup, 7);
        header.status_or_channel_sequence = SmbNtStatus::MORE_PROCESSING_REQUIRED.0;
        let validate = |header: &Smb2Header, state: &ActorState, signed: bool| {
            let mut packet = response_packet(header.clone(), b"setup");
            if signed {
                key.sign_packet(&mut packet).unwrap();
            }
            let decoded = Smb2Header::decode(&packet).unwrap();
            validate_response_segment(&packet, &decoded, header.command, 7, state, Some(&key))
        };
        assert!(validate(&header, &state, false).is_ok());
        header.flags |= SMB2_FLAGS_SIGNED;
        assert!(validate(&header, &state, true).is_ok());
        assert!(matches!(
            validate(&header, &state, false),
            Err(SmbConnectionError::SignatureVerificationFailed {
                command: Smb2Command::SessionSetup,
                status,
            }) if status == SmbNtStatus::MORE_PROCESSING_REQUIRED.0
        ));
        header.status_or_channel_sequence = SmbNtStatus::SUCCESS.0;
        assert!(matches!(
            validate(&header, &state, false),
            Err(SmbConnectionError::SignatureVerificationFailed {
                command: Smb2Command::SessionSetup,
                status,
            }) if status == SmbNtStatus::SUCCESS.0
        ));
        header.flags &= !SMB2_FLAGS_SIGNED;
        assert!(matches!(
            validate(&header, &state, false),
            Err(SmbConnectionError::UnsignedResponse { status: 0, .. })
        ));
        header.command = Smb2Command::Echo;
        header.status_or_channel_sequence = SmbNtStatus::MORE_PROCESSING_REQUIRED.0;
        assert!(
            matches!(validate(&header, &state, false), Err(SmbConnectionError::UnsignedResponse { status, .. }) if status == SmbNtStatus::MORE_PROCESSING_REQUIRED.0)
        );
        header.command = Smb2Command::SessionSetup;
        state.signing_key = Some(SmbSigningKey::hmac_sha256([0x35; 16]));
        assert!(matches!(
            validate(&header, &state, false),
            Err(SmbConnectionError::UnsignedResponse { .. })
        ));
    }

    use super::*;
    use crate::crypto::{
        sign_smb2_packet_hmac_sha256, smb311_preauth_hash_sequence, verify_smb2_packet_hmac_sha256,
    };
    use crate::packet::header::{SMB2_FLAGS_ASYNC_COMMAND, SMB2_FLAGS_SERVER_TO_REDIR};
    use crate::test_support::*;
    use crate::transform::{Smb3EncryptionContext, Smb3EncryptionKeys};
    use crate::transport::DirectTcpTransport;
    use tokio::io::duplex;

    #[tokio::test]
    async fn actor_expires_requests_without_a_response() {
        let (client, mut server) = duplex(1024);
        let actor = SmbConnectionActor::spawn_with_timeout(client, Duration::from_millis(10));
        let server_task = tokio::spawn(async move {
            let mut packet = [0u8; 128];
            let _ = tokio::io::AsyncReadExt::read(&mut server, &mut packet).await;
            tokio::time::sleep(Duration::from_millis(50)).await;
        });

        let error = actor
            .request(Smb2Command::Echo, b"no-response".to_vec())
            .await
            .expect_err("request should time out");
        assert!(matches!(error, SmbConnectionError::RequestTimedOut { .. }));
        tokio::time::timeout(Duration::from_secs(1), actor.sender.closed())
            .await
            .unwrap();
        assert!(actor.state().await.is_err());
        server_task.await.expect("server task");
    }

    #[tokio::test]
    async fn actor_dispatches_out_of_order_responses_by_message_id() {
        let (client, server) = duplex(4096);
        let actor = SmbConnectionActor::spawn_with_initial_credits(client, 2);
        let server_task = tokio::spawn(async move {
            let mut transport = DirectTcpTransport::new(server);
            let first = transport.recv_packet().await.expect("first request");
            let second = transport.recv_packet().await.expect("second request");
            let first_header = Smb2Header::decode(&first).expect("first header");
            let second_header = Smb2Header::decode(&second).expect("second header");
            assert_eq!(first_header.command, Smb2Command::Echo);
            assert_eq!(second_header.command, Smb2Command::Echo);
            assert_eq!(first_header.message_id, 0);
            assert_eq!(second_header.message_id, 1);

            transport
                .send_packet(&response_packet(
                    Smb2Header::new(Smb2Command::Echo, second_header.message_id),
                    b"second",
                ))
                .await
                .expect("second response");
            transport
                .send_packet(&response_packet(
                    Smb2Header::new(Smb2Command::Echo, first_header.message_id),
                    b"first",
                ))
                .await
                .expect("first response");
        });

        let first = actor.request(Smb2Command::Echo, b"one".to_vec());
        let second = actor.request(Smb2Command::Echo, b"two".to_vec());
        let (first, second) = tokio::join!(first, second);

        assert_eq!(first.expect("first").body, b"first");
        assert_eq!(second.expect("second").body, b"second");
        let state = actor.state().await.expect("state");
        assert_eq!(state.next_message_id, 2);
        server_task.await.expect("server task");
    }

    #[tokio::test]
    async fn actor_round_trips_related_compound_operations() {
        let (client, server) = duplex(4096);
        let actor = SmbConnectionActor::spawn_with_initial_credits(client, 4);
        let server_task = tokio::spawn(async move {
            let mut transport = DirectTcpTransport::new(server);
            let request = transport.recv_packet().await.expect("compound request");
            let first = Smb2Header::decode(&request).expect("create header");
            let second_offset = first.next_command as usize;
            let second = Smb2Header::decode(&request[second_offset..]).expect("read header");
            let third_offset = second_offset + second.next_command as usize;
            let third = Smb2Header::decode(&request[third_offset..]).expect("close header");

            assert_eq!(first.command, Smb2Command::Create);
            assert_eq!(second.command, Smb2Command::Read);
            assert_eq!(third.command, Smb2Command::Close);
            assert_eq!(
                (first.message_id, second.message_id, third.message_id),
                (0, 1, 3)
            );
            assert_eq!(first.next_command as usize % 8, 0);
            assert_eq!(second.next_command as usize % 8, 0);
            assert_eq!(third.next_command, 0);
            assert_eq!(first.session_id, 0x1111);
            assert_eq!(first.tree_id, 0x2222);
            assert_eq!(second.session_id, u64::MAX);
            assert_eq!(second.tree_id, u32::MAX);
            assert!(second.flags & SMB2_FLAGS_RELATED_OPERATIONS != 0);
            assert!(third.flags & SMB2_FLAGS_RELATED_OPERATIONS != 0);

            transport
                .send_packet(&compound_response_packet(vec![
                    (
                        Smb2Header::new(Smb2Command::Create, first.message_id),
                        b"created".to_vec(),
                    ),
                    (
                        Smb2Header::new(Smb2Command::Read, second.message_id),
                        b"payload".to_vec(),
                    ),
                    (
                        Smb2Header::new(Smb2Command::Close, third.message_id),
                        b"closed".to_vec(),
                    ),
                ]))
                .await
                .expect("compound response");
        });

        actor.set_ids(0x1111, 0x2222).await.expect("ids");
        let responses = actor
            .request_compound(vec![
                SmbCompoundRequest {
                    command: Smb2Command::Create,
                    body: b"create".to_vec(),
                    credit_charge: 0,
                    related: false,
                },
                SmbCompoundRequest {
                    command: Smb2Command::Read,
                    body: b"read".to_vec(),
                    credit_charge: 2,
                    related: true,
                },
                SmbCompoundRequest {
                    command: Smb2Command::Close,
                    body: b"close".to_vec(),
                    credit_charge: 0,
                    related: true,
                },
            ])
            .await
            .expect("compound responses");

        assert_eq!(responses.len(), 3);
        assert!(responses[0].body.starts_with(b"created"));
        assert!(responses[1].body.starts_with(b"payload"));
        assert_eq!(responses[2].body, b"closed");
        assert_eq!(actor.state().await.expect("state").next_message_id, 4);
        server_task.await.expect("server task");
    }

    #[tokio::test]
    async fn actor_collects_split_responses_for_a_compound_request() {
        let (client, server) = duplex(4096);
        let actor = SmbConnectionActor::spawn_with_initial_credits(client, 2);
        let server_task = tokio::spawn(async move {
            let mut transport = DirectTcpTransport::new(server);
            let request = transport.recv_packet().await.expect("compound request");
            let first = Smb2Header::decode(&request).expect("first header");
            let second =
                Smb2Header::decode(&request[first.next_command as usize..]).expect("second header");
            transport
                .send_packet(&response_packet(
                    Smb2Header::new(first.command, first.message_id),
                    b"first",
                ))
                .await
                .expect("first response");
            transport
                .send_packet(&response_packet(
                    Smb2Header::new(second.command, second.message_id),
                    b"second",
                ))
                .await
                .expect("second response");
        });

        let responses = actor
            .request_compound(vec![
                SmbCompoundRequest {
                    command: Smb2Command::Create,
                    body: vec![1],
                    credit_charge: 0,
                    related: false,
                },
                SmbCompoundRequest {
                    command: Smb2Command::Close,
                    body: vec![2],
                    credit_charge: 0,
                    related: true,
                },
            ])
            .await
            .expect("split compound responses");

        assert_eq!(responses[0].body, b"first");
        assert_eq!(responses[1].body, b"second");
        server_task.await.expect("server task");
    }

    #[test]
    fn compound_response_rejects_unaligned_next_command() {
        let mut header = Smb2Header::new(Smb2Command::Create, 0);
        header.next_command = 65;
        let error = decode_compound_responses(&header.encode()).expect_err("reject");
        assert!(matches!(
            error,
            SmbConnectionError::Protocol(crate::SmbClientError::InvalidCompoundNextCommand {
                offset: 65,
                ..
            })
        ));
    }

    #[tokio::test]
    async fn actor_applies_state_updates_before_following_requests() {
        let (client, server) = duplex(4096);
        let actor = SmbConnectionActor::spawn(client);
        let server_task = tokio::spawn(async move {
            let mut transport = DirectTcpTransport::new(server);
            let request = transport.recv_packet().await.expect("request");
            let header = Smb2Header::decode(&request).expect("header");
            assert_eq!(header.session_id, 0x1010);
            assert_eq!(header.tree_id, 0x2020);
            let mut response_header = Smb2Header::new(Smb2Command::Echo, header.message_id);
            response_header.credit_request_response = 32;
            transport
                .send_packet(&response_packet(response_header, b"ok"))
                .await
                .expect("response");
        });

        actor.set_ids(0x1010, 0x2020).await.expect("ids");
        let response = actor
            .request(Smb2Command::Echo, b"probe".to_vec())
            .await
            .expect("response");

        assert_eq!(response.body, b"ok");
        let state = actor.state().await.expect("state");
        assert_eq!(state.available_credits, 32);
        server_task.await.expect("server task");
    }

    #[tokio::test]
    async fn actor_encrypts_requests_and_requires_encrypted_responses() {
        let (client, server) = duplex(4096);
        let actor = SmbConnectionActor::spawn(client);
        let session_id = 0x0102_0304_0506_0708;
        let client_keys = Smb3EncryptionKeys::new([0x11; 16], [0x22; 16]);
        let server_keys = Smb3EncryptionKeys::new([0x22; 16], [0x11; 16]);
        let server_task = tokio::spawn(async move {
            let mut transport = DirectTcpTransport::new(server);
            let mut encryption = Smb3EncryptionContext::new(server_keys).expect("encryption");
            let encrypted_request = transport.recv_packet().await.expect("request");
            assert!(is_smb3_transform(&encrypted_request));
            let request = encryption
                .decrypt(session_id, &encrypted_request)
                .expect("decrypt request");
            let request_header = Smb2Header::decode(&request).expect("request header");
            assert_eq!(request_header.command, Smb2Command::Echo);

            let response = response_packet(
                Smb2Header::new(Smb2Command::Echo, request_header.message_id),
                b"encrypted response",
            );
            let encrypted_response = encryption
                .encrypt(session_id, &response)
                .expect("encrypt response");
            transport
                .send_packet(&encrypted_response)
                .await
                .expect("response");
        });

        actor.set_ids(session_id, 0).await.expect("ids");
        actor
            .enable_encryption(client_keys)
            .await
            .expect("enable encryption");
        let response = actor
            .request(Smb2Command::Echo, b"secret".to_vec())
            .await
            .expect("echo");

        assert_eq!(response.body, b"encrypted response");
        assert!(actor.state().await.expect("state").encryption_enabled);
        server_task.await.expect("server task");
    }

    #[tokio::test]
    async fn actor_preserves_encryption_dispatch_error_for_pending_request() {
        let (client, server) = duplex(4096);
        let actor = SmbConnectionActor::spawn(client);
        let session_id = 0x0102_0304_0506_0708;
        let client_keys = Smb3EncryptionKeys::new([0x11; 16], [0x22; 16]);
        let server_task = tokio::spawn(async move {
            let mut transport = DirectTcpTransport::new(server);
            let request = transport.recv_packet().await.expect("encrypted request");
            assert!(is_smb3_transform(&request));
            transport
                .send_packet(&response_packet(
                    Smb2Header::new(Smb2Command::Echo, 0),
                    b"plaintext response",
                ))
                .await
                .expect("plaintext response");
        });

        actor.set_ids(session_id, 0).await.expect("ids");
        actor
            .enable_encryption(client_keys)
            .await
            .expect("enable encryption");
        let error = actor
            .request(Smb2Command::Echo, b"secret".to_vec())
            .await
            .expect_err("plaintext response must retire the encrypted generation");
        assert!(matches!(
            error,
            SmbConnectionError::ActorStopped { reason }
                if reason == "expected an encrypted SMB3 transform response"
        ));
        server_task.await.expect("server task");
    }

    #[tokio::test]
    async fn actor_preserves_transport_receive_error_for_pending_request() {
        let (client, server) = duplex(4096);
        let actor = SmbConnectionActor::spawn(client);
        let server_task = tokio::spawn(async move {
            let mut transport = DirectTcpTransport::new(server);
            transport.recv_packet().await.expect("request");
            // Drop the peer with a response outstanding to force a receive error.
        });

        let error = actor
            .request(Smb2Command::Echo, b"disconnect".to_vec())
            .await
            .expect_err("peer disconnect must retire the generation");
        assert!(matches!(
            error,
            SmbConnectionError::ActorStopped { reason }
                if reason.starts_with("SMB transport I/O error:")
        ));
        server_task.await.expect("server task");
    }

    #[tokio::test]
    async fn actor_tracks_preauth_hash_for_negotiate_and_session_setup() {
        let (client, server) = duplex(4096);
        let actor = SmbConnectionActor::spawn(client);
        let server_task = tokio::spawn(async move {
            let mut transport = DirectTcpTransport::new(server);
            let mut preauth_packets = Vec::new();

            let negotiate = transport.recv_packet().await.expect("negotiate request");
            let negotiate_header = Smb2Header::decode(&negotiate).expect("negotiate header");
            assert_eq!(negotiate_header.command, Smb2Command::Negotiate);
            preauth_packets.push(negotiate);
            let negotiate_response = response_packet(
                Smb2Header::new(Smb2Command::Negotiate, negotiate_header.message_id),
                b"negotiate-ok",
            );
            transport
                .send_packet(&negotiate_response)
                .await
                .expect("negotiate response");
            preauth_packets.push(negotiate_response);

            let session_setup = transport
                .recv_packet()
                .await
                .expect("session setup request");
            let session_setup_header =
                Smb2Header::decode(&session_setup).expect("session setup header");
            assert_eq!(session_setup_header.command, Smb2Command::SessionSetup);
            preauth_packets.push(session_setup);
            let mut session_setup_response_header =
                Smb2Header::new(Smb2Command::SessionSetup, session_setup_header.message_id);
            session_setup_response_header.session_id = 0x0102_0304_0506_0708;
            let session_setup_response =
                response_packet(session_setup_response_header, b"session-ok");
            transport
                .send_packet(&session_setup_response)
                .await
                .expect("session setup response");
            // The terminal successful SessionSetup response is excluded from the
            // session preauthentication hash used for key derivation.

            let echo = transport.recv_packet().await.expect("echo request");
            let echo_header = Smb2Header::decode(&echo).expect("echo header");
            assert_eq!(echo_header.command, Smb2Command::Echo);
            transport
                .send_packet(&response_packet(
                    Smb2Header::new(Smb2Command::Echo, echo_header.message_id),
                    b"echo-ok",
                ))
                .await
                .expect("echo response");

            smb311_preauth_hash_sequence(preauth_packets.iter().map(Vec::as_slice))
        });

        actor
            .request(Smb2Command::Negotiate, b"negotiate".to_vec())
            .await
            .expect("negotiate");
        actor
            .request_session_setup(b"session".to_vec(), None)
            .await
            .expect("session setup");
        let before_echo = actor
            .state()
            .await
            .expect("state before echo")
            .preauth_integrity_hash;
        actor
            .request(Smb2Command::Echo, b"probe".to_vec())
            .await
            .expect("echo");
        let after_echo = actor
            .state()
            .await
            .expect("state after echo")
            .preauth_integrity_hash;
        let expected = server_task.await.expect("server task");

        assert_eq!(before_echo, expected);
        assert_eq!(after_echo, expected);
    }

    // This actor-level packet test keeps SESSION_SETUP payloads opaque so it
    // isolates the transcript-to-signature handoff from NTLM/SPNEGO parsing.
    #[tokio::test]
    async fn actor_uses_full_preauth_transcript_for_smb311_final_setup_signature() {
        const SESSION_ID: u64 = 0x0102_0304_0506_0708;
        const SESSION_KEY: [u8; 16] = [0x53; 16];
        let (client, server) = duplex(4096);
        let actor = SmbConnectionActor::spawn(client);
        let server_task = tokio::spawn(async move {
            let mut transport = DirectTcpTransport::new(server);

            let negotiate = transport.recv_packet().await.expect("negotiate request");
            let negotiate_header = Smb2Header::decode(&negotiate).expect("negotiate header");
            assert_eq!(negotiate_header.command, Smb2Command::Negotiate);
            let negotiate_response = response_packet(
                Smb2Header::new(Smb2Command::Negotiate, negotiate_header.message_id),
                b"negotiate response",
            );
            transport
                .send_packet(&negotiate_response)
                .await
                .expect("negotiate response");

            let challenge_request = transport.recv_packet().await.expect("challenge request");
            let challenge_header =
                Smb2Header::decode(&challenge_request).expect("challenge request header");
            let mut challenge_response_header =
                Smb2Header::new(Smb2Command::SessionSetup, challenge_header.message_id);
            challenge_response_header.status_or_channel_sequence =
                SmbNtStatus::MORE_PROCESSING_REQUIRED.0;
            challenge_response_header.session_id = SESSION_ID;
            let challenge_response =
                response_packet(challenge_response_header, b"challenge response");
            transport
                .send_packet(&challenge_response)
                .await
                .expect("challenge response");

            let authenticate_request = transport.recv_packet().await.expect("authenticate request");
            let authenticate_header =
                Smb2Header::decode(&authenticate_request).expect("authenticate header");
            assert_eq!(authenticate_header.command, Smb2Command::SessionSetup);
            assert_eq!(authenticate_header.session_id, SESSION_ID);
            assert_eq!(authenticate_header.flags & SMB2_FLAGS_SIGNED, 0);

            let preauth_hash = smb311_preauth_hash_sequence([
                negotiate.as_slice(),
                negotiate_response.as_slice(),
                challenge_request.as_slice(),
                challenge_response.as_slice(),
                authenticate_request.as_slice(),
            ]);
            let signing_key = derive_smb2_signing_key(
                &SESSION_KEY,
                crate::packet::negotiate::Smb2Dialect::Smb311,
                &preauth_hash,
            )
            .expect("derive signing key");
            let mut final_response_header =
                Smb2Header::new(Smb2Command::SessionSetup, authenticate_header.message_id);
            final_response_header.status_or_channel_sequence = SmbNtStatus::SUCCESS.0;
            final_response_header.session_id = SESSION_ID;
            final_response_header.flags |= SMB2_FLAGS_SIGNED;
            let mut final_response =
                response_packet(final_response_header, b"authentication complete");
            signing_key
                .sign_packet(&mut final_response)
                .expect("sign final session setup response");
            transport
                .send_packet(&final_response)
                .await
                .expect("final session setup response");
        });

        actor
            .request(Smb2Command::Negotiate, b"negotiate request".to_vec())
            .await
            .expect("negotiate");
        let challenge = actor
            .request_session_setup(b"challenge request".to_vec(), None)
            .await
            .expect("challenge session setup");
        assert_eq!(challenge.status(), SmbNtStatus::MORE_PROCESSING_REQUIRED);
        let authenticated = actor
            .request_session_setup(
                b"authenticate request".to_vec(),
                Some((
                    SESSION_KEY.to_vec(),
                    crate::packet::negotiate::Smb2Dialect::Smb311,
                )),
            )
            .await
            .expect("authenticate session setup");
        assert!(authenticated.status().is_success());
        server_task.await.expect("server task");
    }

    async fn echo_with_hmac_signing(
        respond: impl FnOnce(Smb2Header, &[u8]) -> Vec<u8> + Send + 'static,
    ) -> Result<SmbResponse, SmbConnectionError> {
        let key = b"session-signing-key".to_vec();
        let server_key = key.clone();
        let (client, server) = duplex(4096);
        let actor = SmbConnectionActor::spawn(client);
        let server_task = tokio::spawn(async move {
            let mut transport = DirectTcpTransport::new(server);
            let request = transport.recv_packet().await.expect("request");
            let header = Smb2Header::decode(&request).expect("header");
            assert_eq!(header.flags & SMB2_FLAGS_SIGNED, SMB2_FLAGS_SIGNED);
            assert!(verify_smb2_packet_hmac_sha256(&server_key, &request).expect("verify"));
            transport
                .send_packet(&respond(header, &server_key))
                .await
                .expect("response");
        });
        actor
            .set_signing_key(SmbSigningKey::hmac_sha256(key))
            .await
            .expect("signing key");
        let result = actor.request(Smb2Command::Echo, b"ping".to_vec()).await;
        server_task.await.expect("server task");
        result
    }

    fn signed_echo_response(request: Smb2Header, key: &[u8]) -> Vec<u8> {
        let mut header = Smb2Header::new(request.command, request.message_id);
        header.flags |= SMB2_FLAGS_SIGNED;
        let mut response = response_packet(header, b"pong");
        sign_smb2_packet_hmac_sha256(key, &mut response).expect("sign");
        response
    }

    #[tokio::test]
    async fn actor_signs_requests_and_verifies_signed_responses() {
        let response = echo_with_hmac_signing(signed_echo_response)
            .await
            .expect("signed response");
        assert_eq!(response.body, b"pong");
    }

    #[tokio::test]
    async fn actor_verifies_signature_over_original_response_bytes() {
        let response = echo_with_hmac_signing(|request, key| {
            let mut header = Smb2Header::new(request.command, request.message_id);
            header.flags |= SMB2_FLAGS_SIGNED;
            let mut response = response_packet(header, b"pong");
            // The semantic header does not model these reserved bytes, but the
            // signed wire message must remain byte-exact through verification.
            response[32..36].copy_from_slice(&[0x12, 0x34, 0x56, 0x78]);
            sign_smb2_packet_hmac_sha256(key, &mut response).expect("sign response");
            response
        })
        .await
        .expect("signature over original response bytes");
        assert_eq!(response.body, b"pong");
    }

    #[tokio::test]
    async fn actor_rejects_bad_response_signature() {
        let error = echo_with_hmac_signing(|request, key| {
            let mut response = signed_echo_response(request, key);
            *response.last_mut().expect("byte") ^= 0xff;
            response
        })
        .await
        .expect_err("bad signature");
        assert!(matches!(
            error,
            SmbConnectionError::SignatureVerificationFailed {
                command: Smb2Command::Echo,
                status: 0,
            }
        ));
    }

    #[tokio::test]
    async fn actor_rejects_unsigned_response_once_signing_is_enabled() {
        let error = echo_with_hmac_signing(|request, _| {
            let mut header = Smb2Header::new(request.command, request.message_id);
            header.status_or_channel_sequence =
                crate::packet::header::SmbNtStatus::MORE_PROCESSING_REQUIRED.0;
            response_packet(header, b"pong")
        })
        .await
        .expect_err("unsigned response");
        assert!(matches!(
            error,
            SmbConnectionError::UnsignedResponse {
                command: Smb2Command::Echo,
                status: 0xc000_0016,
            }
        ));
    }

    #[tokio::test]
    async fn actor_rejects_response_for_another_command() {
        let (client, server) = duplex(4096);
        let actor = SmbConnectionActor::spawn(client);
        let server_task = tokio::spawn(async move {
            let mut transport = DirectTcpTransport::new(server);
            let request = transport.recv_packet().await.expect("request");
            let header = Smb2Header::decode(&request).expect("header");
            transport
                .send_packet(&response_packet(
                    Smb2Header::new(Smb2Command::Cancel, header.message_id),
                    b"",
                ))
                .await
                .expect("response");
        });
        let error = actor
            .request(Smb2Command::Echo, b"ping".to_vec())
            .await
            .expect_err("command mismatch");
        assert!(matches!(
            error,
            SmbConnectionError::CommandMismatch {
                expected: Smb2Command::Echo,
                actual: Smb2Command::Cancel,
            }
        ));
        server_task.await.expect("server task");
    }

    fn async_interim_error_body() -> Vec<u8> {
        // Empty SMB2 ERROR Response per MS-SMB2 2.2.2 / 3.3.4.2: StructureSize 9,
        // ErrorContextCount 0, Reserved 0, ByteCount 0.
        vec![0x09, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00]
    }

    fn unsigned_pending_interim(message_id: u64, async_id: u64, credits: u16) -> Vec<u8> {
        let mut header = Smb2Header::new(Smb2Command::Write, message_id);
        header.status_or_channel_sequence = SmbNtStatus::PENDING.0;
        header.flags |= SMB2_FLAGS_ASYNC_COMMAND | SMB2_FLAGS_SERVER_TO_REDIR;
        header.set_async_id(async_id);
        header.credit_request_response = credits;
        response_packet(header, &async_interim_error_body())
    }

    fn signed_async_final(
        message_id: u64,
        async_id: u64,
        credits: u16,
        key: &[u8],
        body: &[u8],
    ) -> Vec<u8> {
        let mut header = Smb2Header::new(Smb2Command::Write, message_id);
        header.flags |= SMB2_FLAGS_SIGNED | SMB2_FLAGS_ASYNC_COMMAND | SMB2_FLAGS_SERVER_TO_REDIR;
        header.set_async_id(async_id);
        header.credit_request_response = credits;
        let mut packet = response_packet(header, body);
        sign_smb2_packet_hmac_sha256(key, &mut packet).expect("sign async final");
        packet
    }

    async fn request_with_single_server_response(
        respond: impl FnOnce(Smb2Header, Vec<u8>) -> Vec<Vec<u8>> + Send + 'static,
        signing_key: Vec<u8>,
    ) -> Result<SmbResponse, SmbConnectionError> {
        let server_key = signing_key.clone();
        let (client, server) = duplex(4096);
        let actor = SmbConnectionActor::spawn(client);
        let server_task = tokio::spawn(async move {
            let mut transport = DirectTcpTransport::new(server);
            let request = transport.recv_packet().await.expect("request");
            let header = Smb2Header::decode(&request).expect("header");
            for packet in respond(header, server_key) {
                transport.send_packet(&packet).await.expect("response");
            }
        });
        actor
            .set_signing_key(SmbSigningKey::hmac_sha256(signing_key))
            .await
            .expect("signing key");
        let result = actor.request(Smb2Command::Write, b"payload".to_vec()).await;
        server_task.await.expect("server task");
        result
    }

    #[tokio::test]
    async fn actor_accepts_unsigned_pending_interim_then_signed_async_final() {
        const ASYNC_ID: u64 = 0x0a0b_0c0d_0e0f_1011;
        let key = b"async-signing-key".to_vec();
        let server_key = key.clone();
        let (client, server) = duplex(4096);
        let actor = SmbConnectionActor::spawn(client);
        let server_task = tokio::spawn(async move {
            let mut transport = DirectTcpTransport::new(server);
            let request = transport.recv_packet().await.expect("request");
            let header = Smb2Header::decode(&request).expect("header");
            assert_eq!(header.command, Smb2Command::Write);
            // Signing is enabled on the request; the STATUS_PENDING response
            // below intentionally omits SMB2_FLAGS_SIGNED.
            assert_eq!(header.flags & SMB2_FLAGS_SIGNED, SMB2_FLAGS_SIGNED);
            let message_id = header.message_id;
            let mut interim = Smb2Header::new(Smb2Command::Write, message_id);
            interim.status_or_channel_sequence = SmbNtStatus::PENDING.0;
            interim.flags |= SMB2_FLAGS_ASYNC_COMMAND | SMB2_FLAGS_SERVER_TO_REDIR;
            interim.set_async_id(ASYNC_ID);
            interim.credit_request_response = 4;
            assert_eq!(interim.flags & SMB2_FLAGS_SIGNED, 0);
            transport
                .send_packet(&response_packet(interim, &async_interim_error_body()))
                .await
                .expect("interim");
            // Give the actor a chance to process the interim before the final.
            tokio::task::yield_now().await;
            let mut done = Smb2Header::new(Smb2Command::Write, message_id);
            done.flags |= SMB2_FLAGS_SIGNED | SMB2_FLAGS_ASYNC_COMMAND | SMB2_FLAGS_SERVER_TO_REDIR;
            done.set_async_id(ASYNC_ID);
            done.credit_request_response = 6;
            let mut packet = response_packet(done, b"async-ok");
            sign_smb2_packet_hmac_sha256(&server_key, &mut packet).expect("sign final");
            transport.send_packet(&packet).await.expect("final");
        });
        actor
            .set_signing_key(SmbSigningKey::hmac_sha256(key))
            .await
            .expect("signing key");
        let before = actor.state().await.expect("state").available_credits;
        let response = tokio::time::timeout(
            Duration::from_secs(2),
            actor.request(Smb2Command::Write, b"payload".to_vec()),
        )
        .await
        .expect("timeout")
        .expect("async write");
        // STATUS_PENDING must never surface as operation completion.
        assert_ne!(response.status(), SmbNtStatus::PENDING);
        assert!(response.status().is_success());
        assert_eq!(response.body, b"async-ok");
        let after = actor.state().await.expect("state").available_credits;
        // Both the interim and the final grant credits. The request consumes
        // one credit, then both grants apply:
        // available = before - 1 + 4 + 6.
        assert_eq!(after, before.saturating_sub(1).saturating_add(10));
        server_task.await.expect("server task");
    }

    #[tokio::test]
    async fn actor_extends_request_deadline_on_validated_interim() {
        const ASYNC_ID: u64 = 0x1a2b_3c4d_5e6f_7071;
        let (client, server) = duplex(4096);
        // The final arrives after the original 800ms deadline but within the
        // extension granted by the interim at ~400ms (new deadline ~1200ms).
        let actor = SmbConnectionActor::spawn_with_timeout(client, Duration::from_millis(800));
        let server_task = tokio::spawn(async move {
            let mut transport = DirectTcpTransport::new(server);
            let request = transport.recv_packet().await.expect("request");
            let header = Smb2Header::decode(&request).expect("header");
            let message_id = header.message_id;
            tokio::time::sleep(Duration::from_millis(400)).await;
            let mut interim = Smb2Header::new(header.command, message_id);
            interim.status_or_channel_sequence = SmbNtStatus::PENDING.0;
            interim.flags |= SMB2_FLAGS_ASYNC_COMMAND | SMB2_FLAGS_SERVER_TO_REDIR;
            interim.set_async_id(ASYNC_ID);
            transport
                .send_packet(&response_packet(interim, &async_interim_error_body()))
                .await
                .expect("interim");
            // ~1000ms from send: past the original deadline, inside the extension.
            tokio::time::sleep(Duration::from_millis(600)).await;
            let mut done = Smb2Header::new(header.command, message_id);
            done.flags |= SMB2_FLAGS_ASYNC_COMMAND | SMB2_FLAGS_SERVER_TO_REDIR;
            done.set_async_id(ASYNC_ID);
            transport
                .send_packet(&response_packet(done, b"late-ok"))
                .await
                .expect("final");
        });
        let response = tokio::time::timeout(
            Duration::from_secs(5),
            actor.request(Smb2Command::Write, b"payload".to_vec()),
        )
        .await
        .expect("test timeout")
        .expect("final within extended deadline must succeed");
        assert!(response.status().is_success());
        assert_eq!(response.body, b"late-ok");
        server_task.await.expect("server task");
    }

    #[tokio::test]
    async fn actor_extended_request_still_times_out_without_final() {
        const ASYNC_ID: u64 = 0x2b3c_4d5e_6f70_7181;
        let (client, server) = duplex(4096);
        let actor = SmbConnectionActor::spawn_with_timeout(client, Duration::from_millis(300));
        let server_task = tokio::spawn(async move {
            let mut transport = DirectTcpTransport::new(server);
            let request = transport.recv_packet().await.expect("request");
            let header = Smb2Header::decode(&request).expect("header");
            let mut interim = Smb2Header::new(header.command, header.message_id);
            interim.status_or_channel_sequence = SmbNtStatus::PENDING.0;
            interim.flags |= SMB2_FLAGS_ASYNC_COMMAND | SMB2_FLAGS_SERVER_TO_REDIR;
            interim.set_async_id(ASYNC_ID);
            transport
                .send_packet(&response_packet(interim, &async_interim_error_body()))
                .await
                .expect("interim");
            // Never send the final response.
            tokio::time::sleep(Duration::from_secs(30)).await;
        });
        let started = Instant::now();
        let error = tokio::time::timeout(
            Duration::from_secs(5),
            actor.request(Smb2Command::Write, b"payload".to_vec()),
        )
        .await
        .expect("test timeout")
        .expect_err("extended request without a final must still time out");
        assert!(
            matches!(error, SmbConnectionError::RequestTimedOut { .. }),
            "expected RequestTimedOut, got {error:?}"
        );
        assert!(
            started.elapsed() < Duration::from_secs(3),
            "extended deadline must stay bounded"
        );
        server_task.abort();
        let _ = server_task.await;
    }

    #[tokio::test]
    async fn actor_rejects_unsigned_success_response_when_signing_enabled() {
        let error = request_with_single_server_response(
            |request, _| {
                vec![response_packet(
                    Smb2Header::new(request.command, request.message_id),
                    b"unsigned",
                )]
            },
            b"async-signing-key".to_vec(),
        )
        .await
        .expect_err("unsigned final must fail");
        assert!(
            matches!(
                error,
                SmbConnectionError::UnsignedResponse {
                    command: Smb2Command::Write,
                    status: 0,
                }
            ),
            "unexpected error: {error:?}"
        );
    }

    #[tokio::test]
    async fn invalid_unsigned_response_cannot_grant_credits() {
        let (client, server) = duplex(4096);
        let actor = SmbConnectionActor::spawn(client);
        let server_task = tokio::spawn(async move {
            let mut transport = DirectTcpTransport::new(server);
            let request = transport.recv_packet().await.expect("request");
            let request_header = Smb2Header::decode(&request).expect("request header");
            let mut response_header =
                Smb2Header::new(request_header.command, request_header.message_id);
            response_header.credit_request_response = 5;
            transport
                .send_packet(&response_packet(response_header, b"unsigned"))
                .await
                .expect("response");
        });
        actor
            .set_signing_key(SmbSigningKey::hmac_sha256(b"async-signing-key".to_vec()))
            .await
            .expect("signing key");
        let before = actor.state().await.expect("state").available_credits;
        let error = actor
            .request(Smb2Command::Write, b"payload".to_vec())
            .await
            .expect_err("unsigned response must fail");
        assert!(matches!(error, SmbConnectionError::UnsignedResponse { .. }));
        let after = actor.state().await.expect("state").available_credits;
        assert_eq!(after, before.saturating_sub(1));
        server_task.await.expect("server task");
    }

    #[tokio::test]
    async fn actor_rejects_interim_without_async_flag() {
        let error = request_with_single_server_response(
            |request, _| {
                let mut header = Smb2Header::new(request.command, request.message_id);
                header.status_or_channel_sequence = SmbNtStatus::PENDING.0;
                // Missing SMB2_FLAGS_ASYNC_COMMAND.
                header.flags |= SMB2_FLAGS_SERVER_TO_REDIR;
                vec![response_packet(header, &async_interim_error_body())]
            },
            b"async-signing-key".to_vec(),
        )
        .await
        .expect_err("interim without async flag must fail");
        assert!(
            matches!(error, SmbConnectionError::MalformedAsyncResponse { .. }),
            "unexpected error: {error:?}"
        );
    }

    #[tokio::test]
    async fn actor_rejects_interim_with_zero_async_id() {
        let error = request_with_single_server_response(
            |request, _| {
                let mut header = Smb2Header::new(request.command, request.message_id);
                header.status_or_channel_sequence = SmbNtStatus::PENDING.0;
                header.flags |= SMB2_FLAGS_ASYNC_COMMAND | SMB2_FLAGS_SERVER_TO_REDIR;
                header.set_async_id(0);
                vec![response_packet(header, &async_interim_error_body())]
            },
            b"async-signing-key".to_vec(),
        )
        .await
        .expect_err("zero async id must fail");
        assert!(
            matches!(error, SmbConnectionError::MalformedAsyncResponse { .. }),
            "unexpected error: {error:?}"
        );
    }

    #[tokio::test]
    async fn actor_rejects_interim_with_command_mismatch() {
        let error = request_with_single_server_response(
            |request, _| {
                let mut header = Smb2Header::new(Smb2Command::Read, request.message_id);
                header.status_or_channel_sequence = SmbNtStatus::PENDING.0;
                header.flags |= SMB2_FLAGS_ASYNC_COMMAND | SMB2_FLAGS_SERVER_TO_REDIR;
                header.set_async_id(0x1234);
                vec![response_packet(header, &async_interim_error_body())]
            },
            b"async-signing-key".to_vec(),
        )
        .await
        .expect_err("command mismatch must fail");
        assert!(
            matches!(error, SmbConnectionError::CommandMismatch { .. }),
            "unexpected error: {error:?}"
        );
    }

    #[tokio::test]
    async fn actor_rejects_async_final_with_id_mismatch() {
        const INTERIM_ID: u64 = 0x1111_2222_3333_4444;
        const FINAL_ID: u64 = 0x5555_6666_7777_8888;
        let key = b"async-signing-key".to_vec();
        let server_key = key.clone();
        let (client, server) = duplex(4096);
        let actor = SmbConnectionActor::spawn(client);
        let server_task = tokio::spawn(async move {
            let mut transport = DirectTcpTransport::new(server);
            let request = transport.recv_packet().await.expect("request");
            let header = Smb2Header::decode(&request).expect("header");
            transport
                .send_packet(&unsigned_pending_interim(header.message_id, INTERIM_ID, 1))
                .await
                .expect("interim");
            tokio::task::yield_now().await;
            transport
                .send_packet(&signed_async_final(
                    header.message_id,
                    FINAL_ID,
                    1,
                    &server_key,
                    b"wrong-id",
                ))
                .await
                .expect("final");
        });
        actor
            .set_signing_key(SmbSigningKey::hmac_sha256(key))
            .await
            .expect("signing key");
        let error = actor
            .request(Smb2Command::Write, b"payload".to_vec())
            .await
            .expect_err("async id mismatch must fail");
        assert!(
            matches!(
                error,
                SmbConnectionError::AsyncIdMismatch {
                    expected: INTERIM_ID,
                    actual: FINAL_ID,
                }
            ),
            "unexpected error: {error:?}"
        );
        server_task.await.expect("server task");
    }

    #[tokio::test]
    async fn actor_rejects_async_final_without_async_flag() {
        const ASYNC_ID: u64 = 0x0a0b_0c0d_0e0f_1011;
        let key = b"async-signing-key".to_vec();
        let server_key = key.clone();
        let (client, server) = duplex(4096);
        let actor = SmbConnectionActor::spawn(client);
        let server_task = tokio::spawn(async move {
            let mut transport = DirectTcpTransport::new(server);
            let request = transport.recv_packet().await.expect("request");
            let header = Smb2Header::decode(&request).expect("header");
            transport
                .send_packet(&unsigned_pending_interim(header.message_id, ASYNC_ID, 1))
                .await
                .expect("interim");
            tokio::task::yield_now().await;
            let mut done = Smb2Header::new(Smb2Command::Write, header.message_id);
            done.flags |= SMB2_FLAGS_SIGNED | SMB2_FLAGS_SERVER_TO_REDIR;
            // Missing SMB2_FLAGS_ASYNC_COMMAND and AsyncId correlation.
            let mut packet = response_packet(done, b"no-flag");
            sign_smb2_packet_hmac_sha256(&server_key, &mut packet).expect("sign");
            transport.send_packet(&packet).await.expect("final");
        });
        actor
            .set_signing_key(SmbSigningKey::hmac_sha256(key))
            .await
            .expect("signing key");
        let error = actor
            .request(Smb2Command::Write, b"payload".to_vec())
            .await
            .expect_err("final without async flag must fail");
        assert!(
            matches!(error, SmbConnectionError::MalformedAsyncResponse { .. }),
            "unexpected error: {error:?}"
        );
        server_task.await.expect("server task");
    }

    #[tokio::test]
    async fn actor_accepts_interim_segment_inside_compounded_response() {
        // MS-SMB2 3.3.4.2: an interim may arrive as a segment of a compounded
        // response. The interim stays unsigned, each member keeps its own
        // AsyncId, and every final (sync or async) is signature-validated.
        const ASYNC_ID: u64 = 0x0a0b_0c0d_0e0f_1011;
        let key = b"compound-async-key".to_vec();
        let server_key = key.clone();
        let (client, server) = duplex(4096);
        let actor = SmbConnectionActor::spawn_with_initial_credits(client, 4);
        let server_task = tokio::spawn(async move {
            let mut transport = DirectTcpTransport::new(server);
            let request = transport.recv_packet().await.expect("compound request");
            let first = Smb2Header::decode(&request).expect("first header");
            let second_offset = first.next_command as usize;
            let second = Smb2Header::decode(&request[second_offset..]).expect("second header");
            // Compounded packet: interim for the first member plus the sync
            // final for the second member. The second member completes first;
            // ordering is still by request index.
            let mut interim = Smb2Header::new(Smb2Command::Create, first.message_id);
            interim.status_or_channel_sequence = SmbNtStatus::PENDING.0;
            interim.flags |= SMB2_FLAGS_ASYNC_COMMAND | SMB2_FLAGS_SERVER_TO_REDIR;
            interim.set_async_id(ASYNC_ID);
            interim.credit_request_response = 3;
            let mut second_done = Smb2Header::new(Smb2Command::Read, second.message_id);
            second_done.flags |= SMB2_FLAGS_SIGNED | SMB2_FLAGS_SERVER_TO_REDIR;
            second_done.credit_request_response = 5;
            let mut compounded = compound_response_packet(vec![
                (interim, async_interim_error_body()),
                (second_done, b"second".to_vec()),
            ]);
            // Sign only the final segment; the interim stays unsigned and its
            // signature is skipped. The segment slice includes its padding.
            let second_wire_offset = Smb2Header::decode(&compounded)
                .expect("compounded first")
                .next_command as usize;
            sign_smb2_packet_hmac_sha256(&server_key, &mut compounded[second_wire_offset..])
                .expect("sign second final");
            transport
                .send_packet(&compounded)
                .await
                .expect("compounded interim");
            tokio::task::yield_now().await;
            // Correlated async final for the first member, signed.
            let mut done = Smb2Header::new(Smb2Command::Create, first.message_id);
            done.flags |= SMB2_FLAGS_SIGNED | SMB2_FLAGS_ASYNC_COMMAND | SMB2_FLAGS_SERVER_TO_REDIR;
            done.set_async_id(ASYNC_ID);
            done.credit_request_response = 7;
            let mut packet = response_packet(done, b"first-async");
            sign_smb2_packet_hmac_sha256(&server_key, &mut packet).expect("sign async final");
            transport.send_packet(&packet).await.expect("async final");
        });
        actor
            .set_signing_key(SmbSigningKey::hmac_sha256(key))
            .await
            .expect("signing key");
        let before = actor.state().await.expect("state").available_credits;
        let responses = tokio::time::timeout(
            Duration::from_secs(2),
            actor.request_compound(vec![
                SmbCompoundRequest {
                    command: Smb2Command::Create,
                    body: vec![],
                    credit_charge: 0,
                    related: false,
                },
                SmbCompoundRequest {
                    command: Smb2Command::Read,
                    body: vec![],
                    credit_charge: 0,
                    related: false,
                },
            ]),
        )
        .await
        .expect("timeout")
        .expect("compounded async");
        assert_eq!(responses.len(), 2);
        assert_eq!(responses[0].body, b"first-async");
        assert_eq!(responses[1].body, b"second");
        assert!(responses[0].header.is_async());
        assert!(!responses[1].header.is_async());
        // Interim (3) plus both finals (5 + 7); the compound consumed 2 credits.
        let after = actor.state().await.expect("state").available_credits;
        assert_eq!(after, before.saturating_sub(2).saturating_add(15));
        server_task.await.expect("server task");
    }

    #[tokio::test]
    async fn actor_accepts_standalone_interim_for_compound_member() {
        // A single-segment interim for one member of a compound request must
        // correlate by MessageId, retain that member's AsyncId, and leave the
        // other member pending until its own final arrives.
        const ASYNC_ID: u64 = 0x1234_5678_9abc_def0;
        let key = b"compound-async-key".to_vec();
        let server_key = key.clone();
        let (client, server) = duplex(4096);
        let actor = SmbConnectionActor::spawn_with_initial_credits(client, 4);
        let server_task = tokio::spawn(async move {
            let mut transport = DirectTcpTransport::new(server);
            let request = transport.recv_packet().await.expect("compound request");
            let first = Smb2Header::decode(&request).expect("first header");
            let second_offset = first.next_command as usize;
            let second = Smb2Header::decode(&request[second_offset..]).expect("second header");
            transport
                .send_packet(&unsigned_pending_interim(first.message_id, ASYNC_ID, 2))
                .await
                .expect("standalone interim");
            tokio::task::yield_now().await;
            // Sync final for the second member, signed.
            let mut second_done = Smb2Header::new(Smb2Command::Read, second.message_id);
            second_done.flags |= SMB2_FLAGS_SIGNED | SMB2_FLAGS_SERVER_TO_REDIR;
            second_done.credit_request_response = 4;
            let mut second_packet = response_packet(second_done, b"second");
            sign_smb2_packet_hmac_sha256(&server_key, &mut second_packet).expect("sign second");
            transport
                .send_packet(&second_packet)
                .await
                .expect("second final");
            tokio::task::yield_now().await;
            // Correlated signed async final for the first member.
            transport
                .send_packet(&signed_async_final(
                    first.message_id,
                    ASYNC_ID,
                    6,
                    &server_key,
                    b"first-async",
                ))
                .await
                .expect("async final");
        });
        actor
            .set_signing_key(SmbSigningKey::hmac_sha256(key))
            .await
            .expect("signing key");
        let before = actor.state().await.expect("state").available_credits;
        let responses = tokio::time::timeout(
            Duration::from_secs(2),
            actor.request_compound(vec![
                SmbCompoundRequest {
                    command: Smb2Command::Write,
                    body: vec![],
                    credit_charge: 0,
                    related: false,
                },
                SmbCompoundRequest {
                    command: Smb2Command::Read,
                    body: vec![],
                    credit_charge: 0,
                    related: false,
                },
            ]),
        )
        .await
        .expect("timeout")
        .expect("standalone interim");
        assert_eq!(responses.len(), 2);
        assert_eq!(responses[0].body, b"first-async");
        assert_eq!(responses[1].body, b"second");
        assert!(responses[0].header.is_async());
        assert!(!responses[1].header.is_async());
        let after = actor.state().await.expect("state").available_credits;
        assert_eq!(after, before.saturating_sub(2).saturating_add(12));
        server_task.await.expect("server task");
    }

    #[tokio::test]
    async fn actor_rejects_compound_async_final_with_id_mismatch_and_retires_generation() {
        // A compound member that completed its interim must correlate its
        // final by AsyncId. A mismatched AsyncId is fail-closed: the caller
        // observes AsyncIdMismatch, the bad packet grants no credits, and
        // the transport generation retires so no further request is trusted.
        const INTERIM_ID: u64 = 0x1111_2222_3333_4444;
        const FINAL_ID: u64 = 0x5555_6666_7777_8888;
        let key = b"compound-async-key".to_vec();
        let server_key = key.clone();
        let (client, server) = duplex(4096);
        let actor = SmbConnectionActor::spawn_with_initial_credits(client, 4);
        let server_task = tokio::spawn(async move {
            let mut transport = DirectTcpTransport::new(server);
            let request = transport.recv_packet().await.expect("compound request");
            let first = Smb2Header::decode(&request).expect("first header");
            transport
                .send_packet(&unsigned_pending_interim(first.message_id, INTERIM_ID, 2))
                .await
                .expect("interim");
            tokio::task::yield_now().await;
            // Mismatched AsyncId with a distinctive credit grant (7) that
            // must not be applied. Signed so the failure is attributed to
            // the AsyncId, not to signing.
            transport
                .send_packet(&signed_async_final(
                    first.message_id,
                    FINAL_ID,
                    7,
                    &server_key,
                    b"wrong-id",
                ))
                .await
                .expect("mismatched final");
        });
        actor
            .set_signing_key(SmbSigningKey::hmac_sha256(key))
            .await
            .expect("signing key");
        let before = actor.state().await.expect("state").available_credits;
        let error = tokio::time::timeout(
            Duration::from_secs(2),
            actor.request_compound(vec![
                SmbCompoundRequest {
                    command: Smb2Command::Write,
                    body: vec![],
                    credit_charge: 0,
                    related: false,
                },
                SmbCompoundRequest {
                    command: Smb2Command::Read,
                    body: vec![],
                    credit_charge: 0,
                    related: false,
                },
            ]),
        )
        .await
        .expect("timeout")
        .expect_err("mismatched compound AsyncId must fail");
        assert!(
            matches!(
                error,
                SmbConnectionError::AsyncIdMismatch {
                    expected: INTERIM_ID,
                    actual: FINAL_ID,
                }
            ),
            "unexpected error: {error:?}"
        );
        // Fail-closed: the bad packet (7 credits) is discarded and the
        // generation retires; no further request is trusted.
        tokio::time::timeout(Duration::from_secs(2), actor.sender.closed())
            .await
            .expect("generation must retire");
        assert!(
            actor.state().await.is_err(),
            "actor must stop after malformed compound async"
        );
        assert!(
            actor.request(Smb2Command::Echo, vec![]).await.is_err(),
            "no further request trusted after malformed compound async"
        );
        // The valid interim granted 2 credits before the fatal final, but
        // the bad final's 7 credits must never become usable: the generation
        // is retired, so `before` is only informative here.
        let _ = before;
        server_task.await.expect("server task");
    }

    #[tokio::test]
    async fn actor_rejects_compound_interim_with_zero_async_id_and_retires_generation() {
        // A zero AsyncId in a compounded interim segment is malformed even
        // though NextCommand chaining is valid MS-SMB2 3.3.4.1.3 structure.
        // The packet (interim 5 + final 7 credits) must grant nothing and
        // retire the generation.
        let key = b"compound-async-key".to_vec();
        let server_key = key.clone();
        let (client, server) = duplex(4096);
        let actor = SmbConnectionActor::spawn_with_initial_credits(client, 4);
        let server_task = tokio::spawn(async move {
            let mut transport = DirectTcpTransport::new(server);
            let request = transport.recv_packet().await.expect("compound request");
            let first = Smb2Header::decode(&request).expect("first header");
            let second_offset = first.next_command as usize;
            let second = Smb2Header::decode(&request[second_offset..]).expect("second header");
            let mut bad_interim = Smb2Header::new(Smb2Command::Write, first.message_id);
            bad_interim.status_or_channel_sequence = SmbNtStatus::PENDING.0;
            bad_interim.flags |= SMB2_FLAGS_ASYNC_COMMAND | SMB2_FLAGS_SERVER_TO_REDIR;
            bad_interim.set_async_id(0);
            bad_interim.credit_request_response = 5;
            let mut second_done = Smb2Header::new(Smb2Command::Read, second.message_id);
            second_done.flags |= SMB2_FLAGS_SIGNED | SMB2_FLAGS_SERVER_TO_REDIR;
            second_done.credit_request_response = 7;
            let mut compounded = compound_response_packet(vec![
                (bad_interim, async_interim_error_body()),
                (second_done, b"second".to_vec()),
            ]);
            let second_wire_offset = Smb2Header::decode(&compounded)
                .expect("compounded first")
                .next_command as usize;
            sign_smb2_packet_hmac_sha256(&server_key, &mut compounded[second_wire_offset..])
                .expect("sign second final");
            transport
                .send_packet(&compounded)
                .await
                .expect("compounded bad interim");
        });
        actor
            .set_signing_key(SmbSigningKey::hmac_sha256(key))
            .await
            .expect("signing key");
        let _before = actor.state().await.expect("state").available_credits;
        let error = tokio::time::timeout(
            Duration::from_secs(2),
            actor.request_compound(vec![
                SmbCompoundRequest {
                    command: Smb2Command::Write,
                    body: vec![],
                    credit_charge: 0,
                    related: false,
                },
                SmbCompoundRequest {
                    command: Smb2Command::Read,
                    body: vec![],
                    credit_charge: 0,
                    related: false,
                },
            ]),
        )
        .await
        .expect("timeout")
        .expect_err("zero compound AsyncId must fail");
        assert!(
            matches!(error, SmbConnectionError::MalformedAsyncResponse { .. }),
            "unexpected error: {error:?}"
        );
        tokio::time::timeout(Duration::from_secs(2), actor.sender.closed())
            .await
            .expect("generation must retire");
        assert!(
            actor.state().await.is_err(),
            "actor must stop after zero compound AsyncId"
        );
        assert!(
            actor.request(Smb2Command::Echo, vec![]).await.is_err(),
            "no further request trusted after zero compound AsyncId"
        );
        server_task.await.expect("server task");
    }

    #[tokio::test]
    async fn actor_rejects_unsigned_compound_async_final_and_retires_generation() {
        // Signing is never bypassed for a compound async final: an unsigned
        // final with the correct AsyncId must fail with UnsignedResponse,
        // grant no credits for its distinctive 9-credit grant, and retire
        // the generation.
        const ASYNC_ID: u64 = 0x0a0b_0c0d_0e0f_1011;
        let key = b"compound-async-key".to_vec();
        let (client, server) = duplex(4096);
        let actor = SmbConnectionActor::spawn_with_initial_credits(client, 4);
        let server_task = tokio::spawn(async move {
            let mut transport = DirectTcpTransport::new(server);
            let request = transport.recv_packet().await.expect("compound request");
            let first = Smb2Header::decode(&request).expect("first header");
            transport
                .send_packet(&unsigned_pending_interim(first.message_id, ASYNC_ID, 2))
                .await
                .expect("interim");
            tokio::task::yield_now().await;
            // Correct AsyncId and SERVER_TO_REDIR, but missing SIGNED while
            // signing is enabled. The 9-credit grant must be discarded.
            let mut unsigned_final = Smb2Header::new(Smb2Command::Write, first.message_id);
            unsigned_final.flags |= SMB2_FLAGS_ASYNC_COMMAND | SMB2_FLAGS_SERVER_TO_REDIR;
            unsigned_final.set_async_id(ASYNC_ID);
            unsigned_final.credit_request_response = 9;
            transport
                .send_packet(&response_packet(unsigned_final, b"unsigned-final"))
                .await
                .expect("unsigned final");
        });
        actor
            .set_signing_key(SmbSigningKey::hmac_sha256(key))
            .await
            .expect("signing key");
        let _before = actor.state().await.expect("state").available_credits;
        let error = tokio::time::timeout(
            Duration::from_secs(2),
            actor.request_compound(vec![
                SmbCompoundRequest {
                    command: Smb2Command::Write,
                    body: vec![],
                    credit_charge: 0,
                    related: false,
                },
                SmbCompoundRequest {
                    command: Smb2Command::Read,
                    body: vec![],
                    credit_charge: 0,
                    related: false,
                },
            ]),
        )
        .await
        .expect("timeout")
        .expect_err("unsigned compound async final must fail");
        assert!(
            matches!(error, SmbConnectionError::UnsignedResponse { .. }),
            "unexpected error: {error:?}"
        );
        tokio::time::timeout(Duration::from_secs(2), actor.sender.closed())
            .await
            .expect("generation must retire");
        assert!(
            actor.state().await.is_err(),
            "actor must stop after unsigned compound final"
        );
        assert!(
            actor.request(Smb2Command::Echo, vec![]).await.is_err(),
            "no further request trusted after unsigned compound final"
        );
        server_task.await.expect("server task");
    }

    #[tokio::test]
    async fn actor_rejects_interim_without_server_to_redir() {
        let error = request_with_single_server_response(
            |request, _| {
                let mut header = Smb2Header::new(request.command, request.message_id);
                header.status_or_channel_sequence = SmbNtStatus::PENDING.0;
                // Missing SMB2_FLAGS_SERVER_TO_REDIR.
                header.flags |= SMB2_FLAGS_ASYNC_COMMAND;
                header.set_async_id(0x1234);
                vec![response_packet(header, &async_interim_error_body())]
            },
            b"async-signing-key".to_vec(),
        )
        .await
        .expect_err("interim without server flag must fail");
        assert!(
            matches!(error, SmbConnectionError::MalformedAsyncResponse { .. }),
            "unexpected error: {error:?}"
        );
    }

    #[tokio::test]
    async fn actor_rejects_async_final_without_server_to_redir() {
        const ASYNC_ID: u64 = 0x0a0b_0c0d_0e0f_1011;
        let key = b"async-signing-key".to_vec();
        let server_key = key.clone();
        let (client, server) = duplex(4096);
        let actor = SmbConnectionActor::spawn(client);
        let server_task = tokio::spawn(async move {
            let mut transport = DirectTcpTransport::new(server);
            let request = transport.recv_packet().await.expect("request");
            let header = Smb2Header::decode(&request).expect("header");
            transport
                .send_packet(&unsigned_pending_interim(header.message_id, ASYNC_ID, 1))
                .await
                .expect("interim");
            tokio::task::yield_now().await;
            let mut done = Smb2Header::new(Smb2Command::Write, header.message_id);
            // Missing SMB2_FLAGS_SERVER_TO_REDIR.
            done.flags |= SMB2_FLAGS_SIGNED | SMB2_FLAGS_ASYNC_COMMAND;
            done.set_async_id(ASYNC_ID);
            let mut packet = response_packet(done, b"no-server-flag");
            sign_smb2_packet_hmac_sha256(&server_key, &mut packet).expect("sign");
            transport.send_packet(&packet).await.expect("final");
        });
        actor
            .set_signing_key(SmbSigningKey::hmac_sha256(key))
            .await
            .expect("signing key");
        let error = actor
            .request(Smb2Command::Write, b"payload".to_vec())
            .await
            .expect_err("final without server flag must fail");
        assert!(
            matches!(error, SmbConnectionError::MalformedAsyncResponse { .. }),
            "unexpected error: {error:?}"
        );
        server_task.await.expect("server task");
    }

    #[tokio::test]
    async fn actor_rejects_interim_with_malformed_error_body() {
        // Every shape violation of the empty ERROR response (MS-SMB2 2.2.2) is
        // fail-closed; Reserved (byte 3) is the only ignored field.
        let malformed: Vec<Vec<u8>> = vec![
            vec![],
            vec![0x09, 0x00, 0x00],
            vec![0x08, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00],
            vec![0x09, 0x00, 0x01, 0x00, 0x00, 0x00, 0x00, 0x00],
            vec![0x09, 0x00, 0x00, 0x00, 0x01, 0x00, 0x00, 0x00],
            vec![0x09, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00],
            b"interim".to_vec(),
        ];
        for body in malformed {
            let body_for_assert = body.clone();
            let error = request_with_single_server_response(
                move |request, _| {
                    let mut header = Smb2Header::new(request.command, request.message_id);
                    header.status_or_channel_sequence = SmbNtStatus::PENDING.0;
                    header.flags |= SMB2_FLAGS_ASYNC_COMMAND | SMB2_FLAGS_SERVER_TO_REDIR;
                    header.set_async_id(0x1234);
                    vec![response_packet(header, &body)]
                },
                b"async-signing-key".to_vec(),
            )
            .await
            .expect_err("malformed interim body must fail");
            assert!(
                matches!(error, SmbConnectionError::MalformedAsyncResponse { .. }),
                "unexpected error for {body_for_assert:?}: {error:?}"
            );
        }
    }

    #[tokio::test]
    async fn actor_accepts_interim_with_nonzero_reserved() {
        // MS-SMB2 2.2.2: clients must ignore the Reserved byte.
        const ASYNC_ID: u64 = 0x0a0b_0c0d_0e0f_1011;
        let key = b"async-signing-key".to_vec();
        let server_key = key.clone();
        let (client, server) = duplex(4096);
        let actor = SmbConnectionActor::spawn(client);
        let server_task = tokio::spawn(async move {
            let mut transport = DirectTcpTransport::new(server);
            let request = transport.recv_packet().await.expect("request");
            let header = Smb2Header::decode(&request).expect("header");
            let mut interim = Smb2Header::new(Smb2Command::Write, header.message_id);
            interim.status_or_channel_sequence = SmbNtStatus::PENDING.0;
            interim.flags |= SMB2_FLAGS_ASYNC_COMMAND | SMB2_FLAGS_SERVER_TO_REDIR;
            interim.set_async_id(ASYNC_ID);
            interim.credit_request_response = 1;
            let body = vec![0x09, 0x00, 0x00, 0xff, 0x00, 0x00, 0x00, 0x00];
            transport
                .send_packet(&response_packet(interim, &body))
                .await
                .expect("interim");
            tokio::task::yield_now().await;
            let mut done = Smb2Header::new(Smb2Command::Write, header.message_id);
            done.flags |= SMB2_FLAGS_SIGNED | SMB2_FLAGS_ASYNC_COMMAND | SMB2_FLAGS_SERVER_TO_REDIR;
            done.set_async_id(ASYNC_ID);
            let mut packet = response_packet(done, b"async-ok");
            sign_smb2_packet_hmac_sha256(&server_key, &mut packet).expect("sign final");
            transport.send_packet(&packet).await.expect("final");
        });
        actor
            .set_signing_key(SmbSigningKey::hmac_sha256(key))
            .await
            .expect("signing key");
        let response = tokio::time::timeout(
            Duration::from_secs(2),
            actor.request(Smb2Command::Write, b"payload".to_vec()),
        )
        .await
        .expect("timeout")
        .expect("reserved byte must be ignored");
        assert_eq!(response.body, b"async-ok");
        server_task.await.expect("server task");
    }
}
