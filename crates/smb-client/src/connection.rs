//! Error and response types shared by the connection actor and the operations built on it.

use crate::packet::header::{Smb2Command, Smb2Header, SmbNtStatus, SMB2_HEADER_BYTES};
use crate::transport::SmbTransportError;
use crate::SmbClientError;

#[derive(Debug, thiserror::Error)]
pub enum SmbConnectionError {
    #[error(transparent)]
    Transport(#[from] SmbTransportError),

    #[error(transparent)]
    Protocol(#[from] SmbClientError),

    #[error("SMB response command mismatch: expected {expected:?}, got {actual:?}")]
    CommandMismatch {
        expected: Smb2Command,
        actual: Smb2Command,
    },

    #[error("SMB response message id mismatch: expected {expected}, got {actual}")]
    MessageIdMismatch { expected: u64, actual: u64 },

    #[error("SMB response message id was not pending: {actual}")]
    UnexpectedMessageId { actual: u64 },

    #[error("SMB {command:?} response signature verification failed with status 0x{status:08x}")]
    SignatureVerificationFailed { command: Smb2Command, status: u32 },

    #[error(
        "SMB {command:?} response with status 0x{status:08x} was not signed after signing became mandatory"
    )]
    UnsignedResponse { command: Smb2Command, status: u32 },

    #[error("SMB async response is malformed: {reason}")]
    MalformedAsyncResponse { reason: &'static str },

    #[error("SMB async id mismatch: expected 0x{expected:016x}, got 0x{actual:016x}")]
    AsyncIdMismatch { expected: u64, actual: u64 },

    #[error("SMB async responses are not supported for compound requests")]
    AsyncCompoundNotSupported,

    #[error("SMB {command:?} returned unexpected status 0x{status:08x}")]
    UnexpectedStatus { command: Smb2Command, status: u32 },

    #[error(
        "SMB QueryDirectory returned unexpected status 0x{status:08x} \
         (message_id={message_id}, class=0x{file_information_class:02x}, \
         flags=0x{flags:02x}, file_index={file_index}, \
         file_id_persistent=0x{file_id_persistent:016x}, \
         file_id_volatile=0x{file_id_volatile:016x}, file_name_bytes={file_name_bytes}, \
         output_buffer_length={output_buffer_length}, request_credit_charge={request_credit_charge}, \
         response_credits_granted={response_credits_granted})"
    )]
    UnexpectedQueryDirectoryStatus {
        status: u32,
        message_id: u64,
        file_information_class: u8,
        flags: u8,
        file_index: u32,
        file_id_persistent: u64,
        file_id_volatile: u64,
        file_name_bytes: usize,
        output_buffer_length: u32,
        request_credit_charge: u16,
        response_credits_granted: u16,
    },

    #[error("SMB Ioctl {name} (0x{ctl_code:08x}) returned unexpected status 0x{status:08x}")]
    UnexpectedFsctlStatus {
        name: &'static str,
        ctl_code: u32,
        status: u32,
    },

    #[error("SMB write accepted {actual} bytes for expected {expected}")]
    ShortWrite { expected: u32, actual: u32 },

    #[error("SMB connection actor request queue closed")]
    RequestQueueClosed,

    #[error("SMB connection actor response channel closed")]
    ResponseCanceled,

    #[error("SMB request timed out after {seconds} seconds")]
    RequestTimedOut { seconds: u64 },

    #[error("SMB request needs {required} credits but only {available} are available")]
    InsufficientCredits { required: u16, available: u16 },

    #[error("SMB connection actor stopped: {reason}")]
    ActorStopped { reason: String },
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct SmbResponse {
    pub header: Smb2Header,
    pub body: Vec<u8>,
}

impl SmbResponse {
    /// Re-encodes this decoded response's semantic fields; this is not a byte-exact
    /// copy of the received wire packet. Integrity checks must use the original bytes.
    pub fn to_packet(&self) -> Vec<u8> {
        let mut packet = Vec::with_capacity(SMB2_HEADER_BYTES + self.body.len());
        packet.extend_from_slice(&self.header.encode());
        packet.extend_from_slice(&self.body);
        packet
    }

    pub fn status(&self) -> SmbNtStatus {
        self.header.status()
    }

    pub fn ensure_success(&self, command: Smb2Command) -> Result<(), SmbConnectionError> {
        let status = self.status();
        if status.is_success() {
            Ok(())
        } else {
            Err(SmbConnectionError::UnexpectedStatus {
                command,
                status: status.0,
            })
        }
    }
}
