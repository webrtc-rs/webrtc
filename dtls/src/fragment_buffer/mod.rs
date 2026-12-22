#[cfg(test)]
mod fragment_buffer_test;

use std::collections::HashMap;

use crate::content::*;
use crate::error::*;
use crate::handshake::handshake_header::*;
use crate::handshake::HandshakeType;
use crate::record_layer::record_layer_header::*;

// Everything below is reachable by an unauthenticated sender, so every dimension of the buffer is
// bounded: total bytes, message sequence numbers, message length, and fragments per message.

/// Most bytes of fragment data held at once.
const FRAGMENT_BUFFER_MAX_SIZE: usize = 2_000_000;

/// Message sequence numbers accepted in one handshake. The longest DTLS 1.2 flight sequence uses
/// 7 per sender, and retransmissions reuse their numbers.
///
/// This is an absolute bound rather than a cap on how many messages may be buffered: with the
/// latter, junk under arbitrary sequence numbers could occupy every slot and lock the genuine
/// messages out. It also bounds the `HandshakeCache`, which keeps every message popped here.
pub(crate) const MAX_HANDSHAKE_MESSAGES: u16 = 32;

/// Longest handshake message reassembled. Certificate chains are the only large ones, and other
/// stacks stop at 16 to 128 KiB.
pub(crate) const MAX_HANDSHAKE_MESSAGE_LENGTH: usize = 128 * 1024;

/// Most fragments buffered for one message. Peers fragment at the path MTU, so a message of
/// [`MAX_HANDSHAKE_MESSAGE_LENGTH`] takes about 110 of them.
pub(crate) const MAX_FRAGMENTS_PER_MESSAGE: usize = 256;

struct Fragment {
    offset: usize,
    data: Vec<u8>,
}

impl Fragment {
    fn end(&self) -> usize {
        self.offset + self.data.len()
    }
}

/// A message being reassembled.
struct FragmentedMessage {
    handshake_type: HandshakeType,
    length: u32,
    epoch: u16,
    /// Sorted by offset. No fragment contains another, so they are sorted by end as well.
    fragments: Vec<Fragment>,
}

impl FragmentedMessage {
    /// Adds a non-empty fragment, unless it is redundant or the message is at its fragment cap.
    fn insert(&mut self, offset: usize, data: &[u8]) {
        let end = offset + data.len();
        // A retransmission must not use up the cap.
        if self
            .fragments
            .iter()
            .any(|f| f.offset <= offset && end <= f.end())
        {
            return;
        }
        self.fragments
            .retain(|f| f.offset < offset || end < f.end());
        if self.fragments.len() >= MAX_FRAGMENTS_PER_MESSAGE {
            return;
        }
        let index = self.fragments.partition_point(|f| f.offset < offset);
        self.fragments.insert(
            index,
            Fragment {
                offset,
                data: data.to_vec(),
            },
        );
    }

    fn size(&self) -> usize {
        self.fragments.iter().map(|f| f.data.len()).sum()
    }

    fn is_complete(&self) -> bool {
        let mut covered = 0;
        for f in &self.fragments {
            if f.offset > covered {
                return false;
            }
            covered = f.end();
        }
        covered == self.length as usize
    }

    /// Appends the body of a complete message to `out`. Fragments may overlap, as they do when a
    /// peer retransmits with a smaller MTU [RFC6347 Section-4.2.3].
    fn append_to(&self, out: &mut Vec<u8>) {
        let mut covered = 0;
        for f in &self.fragments {
            out.extend_from_slice(&f.data[covered - f.offset..]);
            covered = f.end();
        }
    }
}

pub(crate) struct FragmentBuffer {
    // map of MessageSequenceNumbers to the messages being reassembled
    cache: HashMap<u16, FragmentedMessage>,

    // bytes of fragment data in cache
    size: usize,

    current_message_sequence_number: u16,
}

impl FragmentBuffer {
    pub fn new() -> Self {
        FragmentBuffer {
            cache: HashMap::new(),
            size: 0,
            current_message_sequence_number: 0,
        }
    }

    // Attempts to push a DTLS packet to the FragmentBuffer
    // when it returns true the packet is a handshake record, and it shouldn't be handled further.
    // Fragments that are stale or past a limit are dropped, as if they had been lost.
    // when an error returns, the record is malformed or doesn't fit, and none of it was buffered
    pub fn push(&mut self, buf: &[u8]) -> Result<bool> {
        let mut reader = buf;
        let record_layer_header = RecordLayerHeader::unmarshal(&mut reader)?;

        // Fragment isn't a handshake, we don't need to handle it
        if record_layer_header.content_type != ContentType::Handshake {
            return Ok(false);
        }

        let new_size = self.size + buf.len();
        if new_size >= FRAGMENT_BUFFER_MAX_SIZE {
            return Err(Error::ErrFragmentBufferOverflow {
                new_size,
                max_size: FRAGMENT_BUFFER_MAX_SIZE,
            });
        }

        // Validate the whole record before buffering any of it.
        let fragments = parse_fragments(reader)?;
        for (header, data) in fragments {
            self.insert(record_layer_header.epoch, &header, data);
        }

        Ok(true)
    }

    fn insert(&mut self, epoch: u16, header: &HandshakeHeader, data: &[u8]) {
        let seq_num = header.message_sequence;
        if seq_num < self.current_message_sequence_number || seq_num >= MAX_HANDSHAKE_MESSAGES {
            return;
        }
        // Carries nothing, unless the message itself is empty.
        if data.is_empty() && header.length != 0 {
            return;
        }

        let message = self
            .cache
            .entry(seq_num)
            .or_insert_with(|| FragmentedMessage {
                handshake_type: header.handshake_type,
                length: header.length,
                epoch,
                fragments: vec![],
            });
        // Every fragment of a message repeats its type and length [RFC6347 Section-4.2.3].
        // Requiring one epoch keeps plaintext from completing a message that started encrypted.
        if message.handshake_type != header.handshake_type
            || message.length != header.length
            || message.epoch != epoch
            || data.is_empty()
        {
            return;
        }

        let old_size = message.size();
        message.insert(header.fragment_offset as usize, data);
        self.size = self.size - old_size + message.size();
    }

    pub fn pop(&mut self) -> Result<(Vec<u8>, u16)> {
        let seq_num = self.current_message_sequence_number;
        if !self
            .cache
            .get(&seq_num)
            .is_some_and(FragmentedMessage::is_complete)
        {
            return Err(Error::ErrEmptyFragment);
        }
        let Some(message) = self.cache.remove(&seq_num) else {
            return Err(Error::ErrEmptyFragment);
        };
        self.size -= message.size();
        // Can't overflow: sequence numbers from MAX_HANDSHAKE_MESSAGES on are never buffered.
        self.current_message_sequence_number += 1;

        let header = HandshakeHeader {
            handshake_type: message.handshake_type,
            length: message.length,
            message_sequence: seq_num,
            fragment_offset: 0,
            fragment_length: message.length,
        };
        let mut content = Vec::with_capacity(HANDSHAKE_HEADER_LENGTH + message.length as usize);
        header.marshal(&mut content)?;
        message.append_to(&mut content);

        Ok((content, message.epoch))
    }
}

/// Splits the body of a handshake record into its fragments.
fn parse_fragments(mut buf: &[u8]) -> Result<Vec<(HandshakeHeader, &[u8])>> {
    let mut fragments = vec![];
    while !buf.is_empty() {
        let header = HandshakeHeader::unmarshal(&mut buf)?;
        let length = header.length as usize;
        let fragment_length = header.fragment_length as usize;
        if length > MAX_HANDSHAKE_MESSAGE_LENGTH
            || header.fragment_offset as usize + fragment_length > length
            || fragment_length > buf.len()
        {
            return Err(Error::ErrLengthMismatch);
        }
        let (data, rest) = buf.split_at(fragment_length);
        fragments.push((header, data));
        buf = rest;
    }
    Ok(fragments)
}
