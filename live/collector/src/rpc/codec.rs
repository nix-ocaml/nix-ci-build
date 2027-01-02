//! A 5 MiB protobuf frame can hold millions of two-byte records. Check
//! repeated-field counts on the borrowed frame before Prost allocates them.
//! Prost still handles all field decoding, unknown fields and serialization.
use super::wire::{EventBatch, RegisterRequest};
use bytes::Buf;
use prost::{
    Message,
    encoding::{DecodeContext, WireType, decode_key, skip_field},
};
use tonic::{
    Status,
    codec::{Codec, DecodeBuf, Decoder},
};
use tonic_prost::ProstCodec;

#[derive(Default)]
pub struct Bounded<T, U>(ProstCodec<T, U>);
pub struct Checked<U>(std::marker::PhantomData<U>);

#[derive(Clone, Copy)]
pub enum Shape {
    Registration,
    Job,
    Batch,
    Event,
    Matrix,
    Derivation,
    Identity,
    Selection,
}
pub trait Input: Message + Default + Send + 'static {
    const SHAPE: Shape;
}
impl Input for RegisterRequest {
    const SHAPE: Shape = Shape::Registration;
}
impl Input for EventBatch {
    const SHAPE: Shape = Shape::Batch;
}

impl<T: Message + Send + 'static, U: Input> Codec for Bounded<T, U> {
    type Encode = T;
    type Decode = U;
    type Encoder = <ProstCodec<T, U> as Codec>::Encoder;
    type Decoder = Checked<U>;
    fn encoder(&mut self) -> Self::Encoder {
        self.0.encoder()
    }
    fn decoder(&mut self) -> Self::Decoder {
        Checked(std::marker::PhantomData)
    }
}

fn malformed(_: impl std::fmt::Debug) -> Status {
    Status::invalid_argument("Invalid protobuf frame")
}
fn check(mut bytes: &[u8], shape: Shape, budget: &mut usize) -> Result<(), Status> {
    use Shape::*;
    let mut counts = [0usize; 24];
    while !bytes.is_empty() {
        let (tag, wire) = decode_key(&mut bytes).map_err(malformed)?;
        if wire != WireType::LengthDelimited || tag as usize >= counts.len() {
            skip_field(wire, tag, &mut bytes, DecodeContext::default()).map_err(malformed)?;
            continue;
        }
        let n = prost::decode_length_delimiter(&mut bytes).map_err(malformed)?;
        let (field, rest) = bytes.split_at_checked(n).ok_or_else(|| malformed(()))?;
        bytes = rest;
        // Nested message field numbers from reporting.proto. String and byte
        // fields are skipped in constant time, including binary log payloads.
        let (limit, child) = match (shape, tag) {
            (Batch, 3) => (512, Some(Event)),
            (Registration, 3) => (1, Some(Job)),
            (Event, 19) => (4096, Some(Matrix)),
            (Event, 20) => (4096, Some(Derivation)),
            (Derivation, 7) => (4096, Some(Identity)),
            (Derivation, 9) => (4096, Some(Selection)),
            (Event, 23) | (Job, 4) | (Matrix, 9) => (64, None),
            (Event, 16..=18)
            | (Job, 8)
            | (Matrix, 6 | 7 | 10)
            | (Derivation, 3..=5 | 8)
            | (Identity, 3)
            | (Selection, 1) => (4096, None),
            _ => continue,
        };
        counts[tag as usize] += 1;
        if counts[tag as usize] > limit {
            return Err(Status::invalid_argument("Too many protobuf entries"));
        }
        // Bound aggregate allocation across nested arrays, even when every
        // individual array fits. Account for the transient JSON representation.
        *budget = budget
            .checked_sub(if child.is_some() { 1024 } else { 128 })
            .ok_or_else(|| Status::resource_exhausted("Batch exceeds decoded memory limit"))?;
        if let Some(child) = child {
            check(field, child, budget)?;
        }
    }
    Ok(())
}

impl<U: Input> Decoder for Checked<U> {
    type Item = U;
    type Error = Status;
    fn decode(&mut self, src: &mut DecodeBuf<'_>) -> Result<Option<U>, Status> {
        let frame = src.copy_to_bytes(src.remaining());
        let mut budget = 32 << 20;
        check(&frame, U::SHAPE, &mut budget)?;
        Ok(Some(U::decode(frame).map_err(malformed)?))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn rejects_oversized_repeated_fields_before_decoding() {
        let mut budget = 32 << 20;
        assert!(check(&[0x1a, 0].repeat(513), Shape::Batch, &mut budget).is_err());
        let msg = super::super::wire::Event {
            derivations: vec![Default::default(); 4097],
            ..Default::default()
        };
        let batch = EventBatch {
            events: vec![msg],
            ..Default::default()
        }
        .encode_to_vec();
        assert!(check(&batch, Shape::Batch, &mut budget).is_err());
        assert!(check(&[0x1a, 0xff, 0x01], Shape::Batch, &mut budget).is_err());
    }
}
