use crate::actor::SmbConnectionActor;
use crate::connection::SmbConnectionError;
use crate::file::{close, open, open_guarded, HandleGuard, SmbHandle};
use crate::packet::create::{
    Smb2CreateDisposition, Smb2CreateOptions, Smb2CreateRequest, Smb2DesiredAccess,
    Smb2FileAttributes,
};
use crate::packet::header::{Smb2Command, SmbNtStatus};
use crate::packet::query_directory::{
    Smb2FileInformationClass, Smb2QueryDirectoryFlags, Smb2QueryDirectoryRequest,
    Smb2QueryDirectoryResponse,
};
use crate::wire::{checked_slice, decode_utf16le, le_u32, le_u64};
use crate::SmbClientError;

/// Single-credit limit; native SMB negotiation does not advertise LARGE_MTU.
pub const DEFAULT_DIRECTORY_OUTPUT_BUFFER_LENGTH: u32 = 64 * 1024;

const FILE_ID_BOTH_DIRECTORY_INFORMATION_FIXED_BYTES: usize = 104;
const FILE_ID_BOTH_DIRECTORY_INFORMATION_SHORT_NAME_OFFSET: usize = 70;
const FILE_ID_BOTH_DIRECTORY_INFORMATION_SHORT_NAME_BYTES: usize = 24;
const FILE_ID_BOTH_DIRECTORY_INFORMATION_FILE_ID_OFFSET: usize = 96;
const FILE_ID_BOTH_DIRECTORY_INFORMATION_FILE_NAME_OFFSET: usize = 104;

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct SmbDirectoryEntry {
    pub file_index: u32,
    pub creation_time: u64,
    pub last_access_time: u64,
    pub last_write_time: u64,
    pub change_time: u64,
    pub end_of_file: u64,
    pub allocation_size: u64,
    pub file_attributes: Smb2FileAttributes,
    pub ea_size: u32,
    pub short_name: Option<String>,
    pub file_id: u64,
    pub file_name: String,
}

fn directory_request(
    path: impl Into<String>,
    desired_access: u32,
    create_disposition: Smb2CreateDisposition,
) -> Smb2CreateRequest {
    Smb2CreateRequest::new(
        path,
        desired_access,
        Smb2FileAttributes::DIRECTORY,
        create_disposition,
        Smb2CreateOptions::DIRECTORY_FILE,
    )
}

pub async fn create_directory(
    connection: &SmbConnectionActor,
    path: impl Into<String>,
) -> Result<SmbHandle, SmbConnectionError> {
    let request = directory_request(
        path,
        Smb2DesiredAccess::GENERIC_WRITE.0
            | Smb2DesiredAccess::FILE_WRITE_ATTRIBUTES.0
            | Smb2DesiredAccess::SYNCHRONIZE.0,
        Smb2CreateDisposition::Create,
    );
    open(connection, request).await
}

fn query_directory_request(handle: &SmbHandle, first: bool) -> Smb2QueryDirectoryRequest {
    Smb2QueryDirectoryRequest {
        file_information_class: Smb2FileInformationClass::FILE_ID_BOTH_DIRECTORY_INFORMATION,
        flags: if first {
            Smb2QueryDirectoryFlags::RESTART_SCANS
        } else {
            Smb2QueryDirectoryFlags::default()
        },
        file_index: 0,
        file_id: handle.file_id,
        // Samba rejects a zero-length FileName even on continuation requests.
        // The server retains the initial search pattern when RestartScan is clear.
        file_name: "*".to_string(),
        output_buffer_length: DEFAULT_DIRECTORY_OUTPUT_BUFFER_LENGTH,
    }
}

/// Query a held handle without changing its lifetime, even at EOF.
pub(crate) async fn query_directory_page(
    connection: &SmbConnectionActor,
    handle: &SmbHandle,
    first: bool,
) -> Result<Option<Vec<SmbDirectoryEntry>>, SmbConnectionError> {
    let request = query_directory_request(handle, first);
    let file_name_bytes = request.file_name.encode_utf16().count() * 2;
    let request_credit_charge = 0;
    let response = connection
        .request_with_credit_charge(
            Smb2Command::QueryDirectory,
            request.encode()?,
            request_credit_charge,
        )
        .await?;
    if response.status() == SmbNtStatus::NO_MORE_FILES {
        return Ok(None);
    }
    let status = response.status();
    if !status.is_success() {
        return Err(SmbConnectionError::UnexpectedQueryDirectoryStatus {
            status: status.0,
            message_id: response.header.message_id,
            file_information_class: request.file_information_class.0,
            flags: request.flags.0,
            file_index: request.file_index,
            file_id_persistent: request.file_id.persistent,
            file_id_volatile: request.file_id.volatile,
            file_name_bytes,
            output_buffer_length: request.output_buffer_length,
            request_credit_charge,
            response_credits_granted: response.header.credit_request_response,
        });
    }
    let page = Smb2QueryDirectoryResponse::decode_packet(&response.to_packet())?;
    if page.output_buffer.is_empty() {
        return Err(SmbClientError::EmptyQueryDirectoryResponse.into());
    }
    Ok(Some(decode_file_id_both_directory_entries(
        &page.output_buffer,
    )?))
}

/// Incremental enumeration tied to one actor and server directory handle.
/// Explicitly close abandoned enumerations. Dropping an unclosed enumeration
/// invalidates the transport synchronously, including cancellation during I/O.
pub struct SmbDirectoryEnumeration {
    connection: SmbConnectionActor,
    handle: Option<SmbHandle>,
    pending: std::collections::VecDeque<SmbDirectoryEntry>,
    first: bool,
}

impl Drop for SmbDirectoryEnumeration {
    fn drop(&mut self) {
        if self.handle.is_some() {
            self.connection.shutdown();
        }
    }
}

impl SmbDirectoryEnumeration {
    pub async fn open(
        connection: &SmbConnectionActor,
        path: impl Into<String>,
    ) -> Result<Self, SmbConnectionError> {
        let request = directory_request(
            path,
            Smb2DesiredAccess::FILE_READ_DATA.0
                | Smb2DesiredAccess::FILE_READ_ATTRIBUTES.0
                | Smb2DesiredAccess::FILE_READ_EA.0
                | Smb2DesiredAccess::SYNCHRONIZE.0,
            Smb2CreateDisposition::Open,
        );
        let handle = open_guarded(connection, request).await?;
        Ok(Self {
            connection: connection.clone(),
            handle: Some(handle),
            pending: Default::default(),
            first: true,
        })
    }

    pub fn is_closed(&self) -> bool {
        self.handle.is_none()
    }

    /// Return at most `limit` entries, retaining any excess wire response entries.
    /// No look-ahead QUERY_DIRECTORY is issued once the requested page is full.
    /// A full final page may therefore require another call to observe EOF.
    pub async fn next_page(
        &mut self,
        limit: std::num::NonZeroUsize,
    ) -> Result<Vec<SmbDirectoryEntry>, SmbConnectionError> {
        let mut guard = HandleGuard(Some(self.connection.clone()));
        let result = self.read_page(limit.get()).await;
        if result.is_err() {
            let _ = self.close().await;
        }
        guard.0 = None;
        result
    }

    async fn read_page(
        &mut self,
        limit: usize,
    ) -> Result<Vec<SmbDirectoryEntry>, SmbConnectionError> {
        let mut entries = Vec::new();
        while entries.len() < limit {
            if let Some(entry) = self.pending.pop_front() {
                entries.push(entry);
                continue;
            }
            let Some(handle) = self.handle.as_ref() else {
                break;
            };
            let Some(page) = query_directory_page(&self.connection, handle, self.first).await?
            else {
                self.close().await?;
                break;
            };
            self.pending.extend(page);
            self.first = false;
        }
        Ok(entries)
    }

    /// Best-effort callers may ignore the result; a failed/cancelled CLOSE leaves
    /// the fallback armed so the generation cannot be reused with a lost handle.
    pub async fn close(&mut self) -> Result<(), SmbConnectionError> {
        if let Some(handle) = self.handle.as_ref() {
            let mut guard = HandleGuard(Some(self.connection.clone()));
            let result = close(&self.connection, handle.clone()).await;
            if result.is_err() {
                self.connection.shutdown();
            }
            self.handle = None;
            self.pending.clear();
            result?;
            guard.0 = None;
        }
        self.pending.clear();
        Ok(())
    }
}

pub async fn list_directory_once(
    connection: &SmbConnectionActor,
    path: impl Into<String>,
) -> Result<Vec<SmbDirectoryEntry>, SmbConnectionError> {
    let mut directory = SmbDirectoryEnumeration::open(connection, path).await?;
    let mut entries = Vec::new();
    while !directory.is_closed() {
        entries.extend(directory.next_page(std::num::NonZeroUsize::MAX).await?);
    }
    Ok(entries)
}

pub fn decode_file_id_both_directory_entries(
    buffer: &[u8],
) -> Result<Vec<SmbDirectoryEntry>, SmbClientError> {
    let mut entries = Vec::new();
    let mut offset = 0usize;
    while offset < buffer.len() {
        let remaining = buffer.len() - offset;
        if remaining < FILE_ID_BOTH_DIRECTORY_INFORMATION_FIXED_BYTES {
            return Err(SmbClientError::BufferRangeOutOfBounds {
                offset,
                length: FILE_ID_BOTH_DIRECTORY_INFORMATION_FIXED_BYTES,
                available: buffer.len(),
            });
        }

        let next_entry_offset = le_u32(buffer, offset) as usize;
        let entry_end = if next_entry_offset == 0 {
            buffer.len()
        } else {
            checked_add_offset(offset, next_entry_offset, buffer.len())?
        };
        let entry = checked_slice(buffer, offset, entry_end - offset)?;
        entries.push(decode_file_id_both_directory_entry(entry)?);

        if next_entry_offset == 0 {
            break;
        }
        offset = entry_end;
    }
    Ok(entries)
}

fn decode_file_id_both_directory_entry(entry: &[u8]) -> Result<SmbDirectoryEntry, SmbClientError> {
    // The current record may end before the overall response buffer does.
    checked_slice(entry, 0, FILE_ID_BOTH_DIRECTORY_INFORMATION_FIXED_BYTES)?;
    let file_name_length = le_u32(entry, 60) as usize;
    let short_name_length = entry[68] as usize;
    if short_name_length > FILE_ID_BOTH_DIRECTORY_INFORMATION_SHORT_NAME_BYTES {
        return Err(SmbClientError::FieldTooLarge {
            field: "file_id_both_directory.short_name",
            length: short_name_length,
            max: FILE_ID_BOTH_DIRECTORY_INFORMATION_SHORT_NAME_BYTES,
        });
    }
    let short_name_bytes = checked_slice(
        entry,
        FILE_ID_BOTH_DIRECTORY_INFORMATION_SHORT_NAME_OFFSET,
        short_name_length,
    )?;
    let short_name = if short_name_bytes.is_empty() {
        None
    } else {
        Some(decode_utf16le(short_name_bytes)?)
    };
    let file_name = decode_utf16le(checked_slice(
        entry,
        FILE_ID_BOTH_DIRECTORY_INFORMATION_FILE_NAME_OFFSET,
        file_name_length,
    )?)?;

    Ok(SmbDirectoryEntry {
        file_index: le_u32(entry, 4),
        creation_time: le_u64(entry, 8),
        last_access_time: le_u64(entry, 16),
        last_write_time: le_u64(entry, 24),
        change_time: le_u64(entry, 32),
        end_of_file: le_u64(entry, 40),
        allocation_size: le_u64(entry, 48),
        file_attributes: Smb2FileAttributes(le_u32(entry, 56)),
        ea_size: le_u32(entry, 64),
        short_name,
        file_id: le_u64(entry, FILE_ID_BOTH_DIRECTORY_INFORMATION_FILE_ID_OFFSET),
        file_name,
    })
}

fn checked_add_offset(
    offset: usize,
    relative_offset: usize,
    available: usize,
) -> Result<usize, SmbClientError> {
    let Some(end) = offset.checked_add(relative_offset) else {
        return Err(SmbClientError::BufferRangeOutOfBounds {
            offset,
            length: relative_offset,
            available,
        });
    };
    if end > available {
        return Err(SmbClientError::BufferRangeOutOfBounds {
            offset,
            length: relative_offset,
            available,
        });
    }
    Ok(end)
}

#[cfg(test)]
mod tests;
