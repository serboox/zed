use std::io::Read;

use anyhow::{Context as _, Result};
use bytes::Bytes;

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Message {
    pub(crate) partition: i32,
    pub(crate) offset: i64,
    /// Milliseconds since 1970, or -1 where the producer sent none.
    pub(crate) timestamp: i64,
    pub(crate) key: Option<Bytes>,
    pub(crate) value: Option<Bytes>,
    /// In the order they were sent, since one name may be there several times.
    pub(crate) headers: Vec<(String, Option<Bytes>)>,
}

#[derive(Debug, Default)]
pub(crate) struct DecodedBatches {
    pub(crate) messages: Vec<Message>,
    /// The offset after the last batch. A compacted or transactional log has gaps,
    /// so this is not always one more than the last message's.
    pub(crate) next_offset: Option<i64>,
}

const LENGTH_FIELD_END: usize = 12;
const MAGIC_PLACE: usize = 16;
const CHECKED_FROM: usize = 21;
/// The producer's id and epoch, and the sequence number of the batch.
const PRODUCER_FIELDS_LENGTH: usize = 8 + 2 + 4;
const HEADER_LENGTH: usize = 61;
const CURRENT_FORMAT: u8 = 2;
/// Guards against a batch that unpacks into more than memory can hold.
const MAX_UNPACKED_BYTES: u64 = 512 * 1024 * 1024;

/// Reads the batches of one partition as the broker stored them. The last one may
/// be cut off by the size the client asked for, which is not a mistake.
pub(crate) fn decode_batches(mut bytes: Bytes, partition: i32) -> Result<DecodedBatches> {
    let mut decoded = DecodedBatches::default();
    while let Some(magic) = bytes.get(MAGIC_PLACE).copied() {
        if magic != CURRENT_FORMAT {
            anyhow::bail!(
                "Partition {partition} has messages in the format that Kafka had before version 0.11, which is not supported"
            );
        }
        let mut reader = Reader(bytes.clone());
        let base_offset = reader.int64()?;
        let length = usize::try_from(reader.int32()?).context("A batch has a negative length")?;
        if bytes.len() < LENGTH_FIELD_END + length {
            break;
        }
        let batch = bytes.split_to(LENGTH_FIELD_END + length);
        let last_offset = decode_batch(batch, base_offset, partition, &mut decoded.messages)
            .with_context(|| {
                format!("Cannot read the batch at offset {base_offset} of partition {partition}")
            })?;
        decoded.next_offset = Some(last_offset.saturating_add(1));
    }
    Ok(decoded)
}

fn decode_batch(
    batch: Bytes,
    base_offset: i64,
    partition: i32,
    messages: &mut Vec<Message>,
) -> Result<i64> {
    if batch.len() < HEADER_LENGTH {
        anyhow::bail!("it is too short");
    }
    let mut reader = Reader(batch.clone());
    reader.take(MAGIC_PLACE + 1)?;
    let checksum = reader.int32()? as u32;
    let found = crc32c(batch.get(CHECKED_FROM..).unwrap_or_default());
    if checksum != found {
        anyhow::bail!("its checksum is wrong");
    }
    let attributes = reader.int16()?;
    let last_offset = base_offset.saturating_add(i64::from(reader.int32()?));
    let base_timestamp = reader.int64()?;
    let max_timestamp = reader.int64()?;
    reader.take(PRODUCER_FIELDS_LENGTH)?;
    let count = reader.int32()?;
    // Marks of the end of a transaction, which are not messages.
    let is_control = attributes & (1 << 5) != 0;
    if is_control {
        return Ok(last_offset);
    }
    let was_stamped_by_the_broker = attributes & (1 << 3) != 0;
    let mut records = Reader(unpacked(reader.0, attributes & 0b111)?);
    for _ in 0..count {
        let length = records.length()?.context("a message has no length")?;
        let mut record = Reader(records.take(length)?);
        record.take(1)?;
        let timestamp_delta = record.varint()?;
        let offset_delta = record.varint()?;
        let key = record.nullable()?;
        let value = record.nullable()?;
        let header_count = record.varint()?;
        let mut headers = Vec::new();
        for _ in 0..header_count {
            let name = record.nullable()?.context("a header has no name")?;
            headers.push((
                String::from_utf8_lossy(&name).into_owned(),
                record.nullable()?,
            ));
        }
        messages.push(Message {
            partition,
            offset: base_offset.saturating_add(offset_delta),
            timestamp: if was_stamped_by_the_broker {
                max_timestamp
            } else {
                base_timestamp.saturating_add(timestamp_delta)
            },
            key,
            value,
            headers,
        });
    }
    Ok(last_offset)
}

struct Reader(Bytes);

impl Reader {
    fn take(&mut self, length: usize) -> Result<Bytes> {
        if self.0.len() < length {
            anyhow::bail!("it ends too early");
        }
        Ok(self.0.split_to(length))
    }

    fn array<const LENGTH: usize>(&mut self) -> Result<[u8; LENGTH]> {
        let bytes = self.take(LENGTH)?;
        <[u8; LENGTH]>::try_from(bytes.as_ref()).context("it ends too early")
    }

    fn int16(&mut self) -> Result<i16> {
        Ok(i16::from_be_bytes(self.array()?))
    }

    fn int32(&mut self) -> Result<i32> {
        Ok(i32::from_be_bytes(self.array()?))
    }

    fn int64(&mut self) -> Result<i64> {
        Ok(i64::from_be_bytes(self.array()?))
    }

    /// Seven bits a byte, the lowest first, with the sign in the lowest bit.
    fn varint(&mut self) -> Result<i64> {
        let mut bits: u64 = 0;
        for position in 0..10 {
            let [byte] = self.array()?;
            bits |= u64::from(byte & 0x7f) << (7 * position);
            if byte & 0x80 == 0 {
                return Ok((bits >> 1) as i64 ^ -((bits & 1) as i64));
            }
        }
        anyhow::bail!("a number in it is too long")
    }

    fn length(&mut self) -> Result<Option<usize>> {
        Ok(usize::try_from(self.varint()?).ok())
    }

    fn nullable(&mut self) -> Result<Option<Bytes>> {
        match self.length()? {
            Some(length) => Ok(Some(self.take(length)?)),
            None => Ok(None),
        }
    }
}

fn unpacked(bytes: Bytes, codec: i16) -> Result<Bytes> {
    match codec {
        0 => Ok(bytes),
        1 => read_all(flate2::read::MultiGzDecoder::new(bytes.as_ref())).context("gzip"),
        2 => unpack_snappy(&bytes).context("snappy"),
        3 => read_all(lz4_flex::frame::FrameDecoder::new(bytes.as_ref())).context("lz4"),
        4 => read_all(zstd::stream::read::Decoder::new(bytes.as_ref())?).context("zstd"),
        other => anyhow::bail!("it is compressed in a way that is not known ({other})"),
    }
}

fn read_all(reader: impl Read) -> Result<Bytes> {
    let mut unpacked = Vec::new();
    reader
        .take(MAX_UNPACKED_BYTES + 1)
        .read_to_end(&mut unpacked)?;
    if unpacked.len() as u64 > MAX_UNPACKED_BYTES {
        anyhow::bail!("the batch is too large to unpack");
    }
    Ok(unpacked.into())
}

/// The Java client cuts the data into blocks with a header of its own in front;
/// others send one plain block.
fn unpack_snappy(bytes: &[u8]) -> Result<Bytes> {
    const JAVA_MARK: [u8; 8] = [0x82, b'S', b'N', b'A', b'P', b'P', b'Y', 0];
    const JAVA_HEADER_LENGTH: usize = 16;
    let unpack = |block: &[u8], already: usize| -> Result<Vec<u8>> {
        let length = snap::raw::decompress_len(block)?;
        if (already + length) as u64 > MAX_UNPACKED_BYTES {
            anyhow::bail!("the batch is too large to unpack");
        }
        Ok(snap::raw::Decoder::new().decompress_vec(block)?)
    };
    if !bytes.starts_with(&JAVA_MARK) {
        return Ok(unpack(bytes, 0)?.into());
    }
    let mut unpacked = Vec::new();
    let mut blocks = Reader(Bytes::copy_from_slice(
        bytes.get(JAVA_HEADER_LENGTH..).unwrap_or_default(),
    ));
    while !blocks.0.is_empty() {
        let length = usize::try_from(blocks.int32()?)?;
        let block = blocks.take(length)?;
        let content = unpack(&block, unpacked.len())?;
        unpacked.extend_from_slice(&content);
    }
    Ok(unpacked.into())
}

const CRC32C_TABLE: [u32; 256] = {
    let mut table = [0; 256];
    let mut index = 0;
    while index < table.len() {
        let mut remainder = index as u32;
        let mut bit = 0;
        while bit < 8 {
            remainder = if remainder & 1 == 1 {
                (remainder >> 1) ^ 0x82f6_3b78
            } else {
                remainder >> 1
            };
            bit += 1;
        }
        table[index] = remainder;
        index += 1;
    }
    table
};

fn crc32c(bytes: &[u8]) -> u32 {
    let mut checksum = u32::MAX;
    for byte in bytes {
        let index = (checksum as u8 ^ byte) as usize;
        let entry = CRC32C_TABLE.get(index).copied().unwrap_or_default();
        checksum = (checksum >> 8) ^ entry;
    }
    !checksum
}

#[cfg(test)]
pub(crate) mod tests {
    use bytes::BytesMut;
    use kafka_protocol::indexmap::IndexMap;
    use kafka_protocol::protocol::StrBytes;
    use kafka_protocol::records::{
        Compression, NO_PARTITION_LEADER_EPOCH, NO_PRODUCER_EPOCH, NO_PRODUCER_ID, Record,
        RecordBatchEncoder, RecordEncodeOptions, TimestampType,
    };

    use super::*;

    pub(crate) fn message(offset: i64, key: Option<&str>, value: Option<&str>) -> Message {
        let bytes = |text: &str| Bytes::copy_from_slice(text.as_bytes());
        Message {
            partition: 0,
            offset,
            timestamp: 1_000 + offset,
            key: key.map(bytes),
            value: value.map(bytes),
            headers: Vec::new(),
        }
    }

    /// A batch made by the code of another author, so that a misreading of the
    /// format is not checked against itself. That code knows no compression here,
    /// so what is compressed goes through `compress`.
    pub(crate) fn encode(
        messages: &[Message],
        compression: Compression,
        compress: impl Fn(&[u8]) -> Vec<u8>,
    ) -> Bytes {
        let first = messages.first().map_or(0, |message| message.offset);
        let records: Vec<Record> = messages
            .iter()
            .map(|message| Record {
                transactional: false,
                control: false,
                delete_horizon: false,
                partition_leader_epoch: NO_PARTITION_LEADER_EPOCH,
                producer_id: NO_PRODUCER_ID,
                producer_epoch: NO_PRODUCER_EPOCH,
                timestamp_type: TimestampType::Creation,
                offset: message.offset,
                sequence: (message.offset - first) as i32,
                timestamp: message.timestamp,
                key: message.key.clone(),
                value: message.value.clone(),
                headers: message
                    .headers
                    .iter()
                    .map(|(name, value)| (StrBytes::from_string(name.clone()), value.clone()))
                    .collect::<IndexMap<_, _>>(),
            })
            .collect();
        let mut encoded = BytesMut::new();
        RecordBatchEncoder::encode_with_custom_compression(
            &mut encoded,
            &records,
            &RecordEncodeOptions {
                version: 2,
                compression,
            },
            Some(|plain: &mut BytesMut, output: &mut BytesMut, _| {
                output.extend_from_slice(&compress(plain));
                Ok(())
            }),
        )
        .expect("a batch is written");
        encoded.freeze()
    }

    fn some_messages() -> Vec<Message> {
        let mut first = message(40, Some("ключ"), Some("{\"a\":1}"));
        first.headers = vec![
            ("trace".to_string(), Some(Bytes::from_static(b"abc"))),
            ("empty".to_string(), None),
        ];
        vec![
            first,
            message(41, None, Some("")),
            message(45, Some("gone"), None),
        ]
    }

    #[test]
    fn the_checksum_is_castagnolis() {
        assert_eq!(crc32c(b"123456789"), 0xe306_9283);
        assert_eq!(crc32c(b""), 0);
    }

    #[test]
    fn a_plain_batch_is_read() {
        let messages = some_messages();
        let batch = encode(&messages, Compression::None, <[u8]>::to_vec);
        let decoded = decode_batches(batch, 0).expect("it is read");
        assert_eq!(decoded.messages, messages);
        assert_eq!(decoded.next_offset, Some(46));
    }

    #[test]
    fn compressed_batches_are_read() {
        use std::io::Write as _;
        let messages = some_messages();
        let gzip = |plain: &[u8]| {
            let mut encoder = flate2::write::GzEncoder::new(Vec::new(), Default::default());
            encoder.write_all(plain).expect("written");
            encoder.finish().expect("finished")
        };
        let lz4 = |plain: &[u8]| {
            let mut encoder = lz4_flex::frame::FrameEncoder::new(Vec::new());
            encoder.write_all(plain).expect("written");
            encoder.finish().expect("finished")
        };
        let zstd = |plain: &[u8]| zstd::stream::encode_all(plain, 0).expect("compressed");
        let snappy = |plain: &[u8]| {
            snap::raw::Encoder::new()
                .compress_vec(plain)
                .expect("compressed")
        };
        let java_snappy = |plain: &[u8]| {
            let mut output = vec![0x82, b'S', b'N', b'A', b'P', b'P', b'Y', 0];
            output.extend([0, 0, 0, 1, 0, 0, 0, 1]);
            for block in plain.chunks(10) {
                let block = snappy(block);
                output.extend((block.len() as i32).to_be_bytes());
                output.extend(block);
            }
            output
        };
        for batch in [
            encode(&messages, Compression::Gzip, gzip),
            encode(&messages, Compression::Lz4, lz4),
            encode(&messages, Compression::Zstd, zstd),
            encode(&messages, Compression::Snappy, snappy),
            encode(&messages, Compression::Snappy, java_snappy),
        ] {
            let decoded = decode_batches(batch, 0).expect("it is read");
            assert_eq!(decoded.messages, messages);
        }
    }

    #[test]
    fn a_batch_that_was_cut_off_is_left_for_the_next_request() {
        let first = encode(
            &[message(0, None, Some("a"))],
            Compression::None,
            <[u8]>::to_vec,
        );
        let second = encode(
            &[message(1, None, Some("b"))],
            Compression::None,
            <[u8]>::to_vec,
        );
        let mut both = BytesMut::from(first.as_ref());
        both.extend_from_slice(&second);
        let whole = both.freeze();
        for length in first.len()..whole.len() {
            let decoded = decode_batches(whole.slice(..length), 0).expect("the first is read");
            assert_eq!(decoded.messages.len(), 1, "{length}");
            assert_eq!(decoded.next_offset, Some(1));
        }
        let decoded = decode_batches(whole, 0).expect("both are read");
        assert_eq!(decoded.messages.len(), 2);
    }

    #[test]
    fn a_damaged_batch_is_an_error_and_never_a_panic() {
        let batch = encode(&some_messages(), Compression::None, <[u8]>::to_vec);
        for position in CHECKED_FROM..batch.len() {
            let mut damaged = batch.to_vec();
            damaged[position] ^= 0x55;
            let error = decode_batches(damaged.into(), 7).expect_err("the checksum tells");
            assert!(format!("{error:#}").contains("partition 7"), "{error:#}");
        }
        // With the checksum made right again, the content itself is what is wrong.
        for position in HEADER_LENGTH..batch.len() {
            for value in [0x00, 0x7f, 0x80, 0xff] {
                let mut damaged = batch.to_vec();
                damaged[position] = value;
                let checksum = crc32c(&damaged[CHECKED_FROM..]);
                damaged[MAGIC_PLACE + 1..CHECKED_FROM].copy_from_slice(&checksum.to_be_bytes());
                decode_batches(damaged.into(), 7).ok();
            }
        }
    }

    #[test]
    fn the_end_of_a_transaction_is_not_a_message() {
        let mut batch = encode(
            &[message(9, Some("x"), Some("y"))],
            Compression::None,
            <[u8]>::to_vec,
        )
        .to_vec();
        batch[CHECKED_FROM + 1] |= 1 << 5;
        let checksum = crc32c(&batch[CHECKED_FROM..]);
        batch[MAGIC_PLACE + 1..CHECKED_FROM].copy_from_slice(&checksum.to_be_bytes());
        let decoded = decode_batches(batch.into(), 0).expect("it is read");
        assert!(decoded.messages.is_empty());
        assert_eq!(decoded.next_offset, Some(10));
    }

    #[test]
    fn the_time_of_the_broker_wins_where_the_topic_says_so() {
        let mut batch = encode(
            &[message(0, None, Some("a")), message(1, None, Some("b"))],
            Compression::None,
            <[u8]>::to_vec,
        )
        .to_vec();
        batch[CHECKED_FROM + 1] |= 1 << 3;
        let checksum = crc32c(&batch[CHECKED_FROM..]);
        batch[MAGIC_PLACE + 1..CHECKED_FROM].copy_from_slice(&checksum.to_be_bytes());
        let decoded = decode_batches(batch.into(), 0).expect("it is read");
        let times: Vec<i64> = decoded
            .messages
            .iter()
            .map(|message| message.timestamp)
            .collect();
        assert_eq!(times, [1_001, 1_001]);
    }

    #[test]
    fn the_format_of_old_servers_is_named() {
        let mut old = vec![0; 40];
        old[MAGIC_PLACE] = 1;
        let error = decode_batches(old.into(), 3).expect_err("it is refused");
        assert!(error.to_string().contains("before version 0.11"));
    }
}
