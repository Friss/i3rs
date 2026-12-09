//! MoTeC's indexed, read-only Fast Upload extension.

use super::*;

const FAST_UPLOAD_HEADER: usize = 4;
const MAX_FAST_UPLOAD_BYTES: usize = 4 * 1024 * 1024;

impl XcpClient {
    pub(crate) fn can_fast_upload(&self, length: usize) -> bool {
        let parameters = self.parameters();
        let max_dto = usize::from(parameters.max_dto);
        // Small requests stay on the standard path. Use the ECU's DTO width
        // for offsets, with a bounded burst and explicit u16 chunk-index / u32
        // byte-count validation.
        if !(512..=DATAGRAM_CAPACITY - super::super::xcp::HEADER_LENGTH).contains(&max_dto) {
            return false;
        }
        let width = max_dto - FAST_UPLOAD_HEADER;
        length > upload_capacity(parameters) * parameters.address_granularity.bytes()
            && length <= MAX_FAST_UPLOAD_BYTES
            && u32::try_from(length).is_ok()
            && length.div_ceil(width) <= usize::from(u16::MAX) + 1
    }

    pub(super) fn fast_upload_exact(
        &mut self,
        length: usize,
        bytes: &mut Vec<u8>,
    ) -> Result<(), XcpError> {
        let parameters = self.parameters();
        let byte_order = parameters.byte_order;
        let width = usize::from(parameters.max_dto) - FAST_UPLOAD_HEADER;
        let wire_length = u32::try_from(length)
            .map_err(|_| XcpError::InvalidFastUpload("request length exceeds 32 bits"))?;
        let chunk_count = length.div_ceil(width);
        if chunk_count > usize::from(u16::MAX) + 1 {
            return Err(XcpError::InvalidFastUpload(
                "request chunk count exceeds 16-bit index",
            ));
        }
        let mut request = [0xf1, 0xff, 0, 0, 0, 0, 0, 0];
        request[4..].copy_from_slice(&byte_order.write_u32(wire_length));

        let start = bytes.len();
        bytes.resize(start + length, 0);
        let destination = &mut bytes[start..];

        if self.fast_upload_generation == u32::MAX {
            self.fast_upload_seen.fill(0);
            self.fast_upload_generation = 0;
        }
        self.fast_upload_generation += 1;
        let generation = self.fast_upload_generation;
        if self.fast_upload_seen.len() < chunk_count {
            self.fast_upload_seen.resize(chunk_count, 0);
        }
        let mut missing = chunk_count;

        // One stateful request advances the device's read position for the
        // block. Charge it even if a response is lost.
        self.requested_upload_bytes = self.requested_upload_bytes.saturating_add(length as u64);
        let (counter, mut deadline) = self.send_command(&request)?;
        // Refresh the idle deadline when new valid chunks arrive so large
        // bursts do not fail on a short per-command timeout, while still
        // capping total burst duration.
        let overall_cap = self.timeout.saturating_mul(10).max(Duration::from_secs(30));
        let overall_deadline = Instant::now().checked_add(overall_cap).unwrap_or(deadline);
        while missing != 0 {
            let size = self.receive_datagram(deadline)?;
            decode_datagram_spans(&self.datagram[..size], &mut self.frame_spans)?;
            let mut progressed = false;
            for index_in_datagram in 0..self.frame_spans.len() {
                let span = self.frame_spans[index_in_datagram];
                if span.counter != counter {
                    continue;
                }
                let reply = &self.datagram[span.start..span.end];
                match reply.first() {
                    Some(0xfe) => {
                        if let Err(ReplyError::DeviceError { code }) = check_reply(reply) {
                            return Err(XcpError::CommandRejected {
                                command: "Fast Upload",
                                code,
                            });
                        }
                        return Err(XcpError::InvalidFastUpload(
                            "expected an indexed data reply",
                        ));
                    }
                    Some(0xff) => {}
                    Some(_) => continue, // Unrelated event or DAQ packet.
                    None => return Err(XcpError::InvalidFastUpload("empty reply")),
                }
                if reply.len() < FAST_UPLOAD_HEADER {
                    return Err(XcpError::InvalidFastUpload("truncated chunk header"));
                }
                let index = usize::from(byte_order.read_u16([reply[2], reply[3]]));
                if index >= chunk_count {
                    return Err(XcpError::InvalidFastUpload(
                        "chunk index exceeds the request",
                    ));
                }
                let offset = index * width;
                let data = &reply[FAST_UPLOAD_HEADER..];
                let expected = width.min(length - offset);
                if data.len() != expected {
                    return Err(XcpError::InvalidFastUpload("wrong chunk length"));
                }
                let slot = &mut destination[offset..offset + expected];
                if self.fast_upload_seen[index] == generation {
                    if slot != data {
                        return Err(XcpError::InvalidFastUpload("conflicting duplicate chunk"));
                    }
                    continue;
                }
                slot.copy_from_slice(data);
                self.fast_upload_seen[index] = generation;
                missing -= 1;
                progressed = true;
            }
            if progressed && let Some(next) = Instant::now().checked_add(self.timeout) {
                deadline = next.min(overall_deadline);
            }
        }
        Ok(())
    }
}
