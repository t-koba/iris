use crate::packet::create::Smb2FileId;
use crate::packet::header::SMB2_HEADER_BYTES;
use crate::packet::set_info::{Smb2FileInfoClass, Smb2InfoType};
use crate::wire::{
    check_fixed_body, checked_body_tail_slice, checked_packet_tail_slice, checked_u16_len,
    checked_u32_len, le_u16, le_u32, le_u64, push_u16, push_u32, push_u64, response_body,
};
use crate::SmbClientError;

const QUERY_INFO_REQUEST_STRUCTURE_SIZE: u16 = 41;
const QUERY_INFO_RESPONSE_STRUCTURE_SIZE: u16 = 9;
const QUERY_INFO_REQUEST_FIXED_BYTES: usize = 40;
const QUERY_INFO_RESPONSE_FIXED_BYTES: usize = 8;
const FILE_INTERNAL_INFORMATION_BYTES: usize = 8;

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Smb2QueryInfoRequest {
    pub info_type: Smb2InfoType,
    pub file_info_class: Smb2FileInfoClass,
    pub output_buffer_length: u32,
    pub additional_information: u32,
    pub flags: u32,
    pub file_id: Smb2FileId,
    pub input_buffer: Vec<u8>,
}

impl Smb2QueryInfoRequest {
    pub fn encode(&self) -> Result<Vec<u8>, SmbClientError> {
        let input_buffer_length =
            checked_u32_len("query_info.input_buffer", self.input_buffer.len())?;
        let input_buffer_offset = if self.input_buffer.is_empty() {
            0
        } else {
            checked_u16_len(
                "query_info.input_buffer_offset",
                SMB2_HEADER_BYTES + QUERY_INFO_REQUEST_FIXED_BYTES,
            )?
        };
        let mut bytes =
            Vec::with_capacity(QUERY_INFO_REQUEST_FIXED_BYTES + self.input_buffer.len());
        push_u16(&mut bytes, QUERY_INFO_REQUEST_STRUCTURE_SIZE);
        bytes.push(self.info_type.to_wire());
        bytes.push(self.file_info_class.0);
        push_u32(&mut bytes, self.output_buffer_length);
        push_u16(&mut bytes, input_buffer_offset);
        push_u16(&mut bytes, 0);
        push_u32(&mut bytes, input_buffer_length);
        push_u32(&mut bytes, self.additional_information);
        push_u32(&mut bytes, self.flags);
        push_u64(&mut bytes, self.file_id.persistent);
        push_u64(&mut bytes, self.file_id.volatile);
        bytes.extend_from_slice(&self.input_buffer);
        Ok(bytes)
    }

    pub fn decode(body: &[u8]) -> Result<Self, SmbClientError> {
        check_fixed_body(
            body,
            QUERY_INFO_REQUEST_FIXED_BYTES,
            QUERY_INFO_REQUEST_STRUCTURE_SIZE,
        )?;
        let input_buffer_length = le_u32(body, 12) as usize;
        let input_buffer_offset = le_u16(body, 8) as usize;
        let input_buffer = if input_buffer_length == 0 {
            Vec::new()
        } else {
            checked_body_tail_slice(
                body,
                input_buffer_offset,
                input_buffer_length,
                QUERY_INFO_REQUEST_FIXED_BYTES,
            )?
            .to_vec()
        };
        Ok(Self {
            info_type: Smb2InfoType::from_wire(body[2])?,
            file_info_class: Smb2FileInfoClass(body[3]),
            output_buffer_length: le_u32(body, 4),
            additional_information: le_u32(body, 16),
            flags: le_u32(body, 20),
            file_id: Smb2FileId {
                persistent: le_u64(body, 24),
                volatile: le_u64(body, 32),
            },
            input_buffer,
        })
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Smb2QueryInfoResponse {
    pub output_buffer: Vec<u8>,
}

impl Smb2QueryInfoResponse {
    pub fn decode_packet(packet: &[u8]) -> Result<Self, SmbClientError> {
        let body = response_body(
            packet,
            QUERY_INFO_RESPONSE_FIXED_BYTES,
            QUERY_INFO_RESPONSE_STRUCTURE_SIZE,
        )?;
        let output_buffer_offset = le_u16(body, 2) as usize;
        let output_buffer_length = le_u32(body, 4) as usize;
        let output_buffer = if output_buffer_length == 0 {
            Vec::new()
        } else {
            checked_packet_tail_slice(
                packet,
                output_buffer_offset,
                output_buffer_length,
                SMB2_HEADER_BYTES + QUERY_INFO_RESPONSE_FIXED_BYTES,
            )?
            .to_vec()
        };
        Ok(Self { output_buffer })
    }
}

pub fn decode_file_internal_information(buffer: &[u8]) -> Result<u64, SmbClientError> {
    if buffer.len() != FILE_INTERNAL_INFORMATION_BYTES {
        return Err(SmbClientError::InvalidFileInternalInformationLength {
            length: buffer.len(),
        });
    }
    Ok(le_u64(buffer, 0))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::packet::header::{Smb2Command, Smb2Header};

    #[test]
    fn query_info_request_round_trips_input_buffer() {
        let request = Smb2QueryInfoRequest {
            info_type: Smb2InfoType::File,
            file_info_class: Smb2FileInfoClass::FILE_INTERNAL_INFORMATION,
            output_buffer_length: FILE_INTERNAL_INFORMATION_BYTES as u32,
            additional_information: 0x0102_0304,
            flags: 0x1112_1314,
            file_id: Smb2FileId {
                persistent: 0x0102_0304_0506_0708,
                volatile: 0x1112_1314_1516_1718,
            },
            input_buffer: b"query".to_vec(),
        };
        let encoded = request.encode().expect("encode");
        assert_eq!(
            Smb2QueryInfoRequest::decode(&encoded).expect("decode"),
            request
        );
        assert_eq!(le_u16(&encoded, 0), QUERY_INFO_REQUEST_STRUCTURE_SIZE);
        assert_eq!(
            le_u16(&encoded, 8),
            (SMB2_HEADER_BYTES + QUERY_INFO_REQUEST_FIXED_BYTES) as u16
        );
    }

    #[test]
    fn query_info_response_decodes_file_internal_information() {
        let file_id = 0x0102_0304_0506_0708_u64;
        let mut packet = Smb2Header::new(Smb2Command::QueryInfo, 4).encode().to_vec();
        packet.extend_from_slice(&[
            9,
            0,
            (SMB2_HEADER_BYTES + QUERY_INFO_RESPONSE_FIXED_BYTES) as u8,
            0,
            8,
            0,
            0,
            0,
        ]);
        packet.extend_from_slice(&file_id.to_le_bytes());
        let response = Smb2QueryInfoResponse::decode_packet(&packet).expect("decode");
        assert_eq!(
            decode_file_internal_information(&response.output_buffer),
            Ok(file_id)
        );
    }

    #[test]
    fn file_internal_information_requires_exactly_eight_bytes() {
        assert_eq!(
            decode_file_internal_information(&[0; 7]),
            Err(SmbClientError::InvalidFileInternalInformationLength { length: 7 })
        );
    }
}
