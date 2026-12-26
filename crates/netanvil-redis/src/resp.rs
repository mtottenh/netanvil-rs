//! RESP (REdis Serialization Protocol) encoder and decoder.
//!
//! Implements the RESP2 wire format used by Redis clients and servers.
//! See <https://redis.io/docs/reference/protocol-spec/>.

use std::fmt;
use std::io;

use bytes::Bytes;
use compio::buf::IoVectoredBuf;
use compio::io::AsyncRead;
use netanvil_net::{Message, StreamReader};

/// Longest status, error or length line accepted.
const MAX_LINE: usize = 64 * 1024;

/// Deepest nesting of arrays accepted. Replies of real commands stay in the
/// single digits.
const MAX_DEPTH: usize = 32;

/// Size of the smallest value on the wire, `+\r\n`.
const MIN_VALUE_LEN: usize = 3;

// ---------------------------------------------------------------------------
// Encoding (client -> server)
// ---------------------------------------------------------------------------

/// Encode a Redis command and its arguments as a RESP array of bulk strings.
///
/// The command itself is the first element; `args` follow.
/// Example: `encode_command("SET", &["mykey".into(), "myvalue".into()])` produces
/// `*3\r\n$3\r\nSET\r\n$5\r\nmykey\r\n$7\r\nmyvalue\r\n`.
pub fn encode_command(command: &str, args: &[Bytes]) -> Vec<u8> {
    let mut message = Message::default();
    append_command(&mut message, command, args);
    message.iter_slice().collect::<Vec<_>>().concat()
}

/// Like [`encode_command`], but does not copy large arguments.
pub(crate) fn append_command(message: &mut Message, command: &str, args: &[Bytes]) {
    message.text(format_args!(
        "*{}\r\n${}\r\n",
        1 + args.len(),
        command.len()
    ));
    message.copy(command.as_bytes());
    for arg in args {
        message.text(format_args!("\r\n${}\r\n", arg.len()));
        message.push(arg);
    }
    message.copy(b"\r\n");
}

// ---------------------------------------------------------------------------
// Response types
// ---------------------------------------------------------------------------

/// A decoded RESP value from a Redis server response.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RespValue {
    /// `+OK\r\n` — simple status string.
    SimpleString(String),
    /// `-ERR message\r\n` — error.
    Error(String),
    /// `:42\r\n` — integer.
    Integer(i64),
    /// `$6\r\nfoobar\r\n` — bulk string. `None` for null bulk string (`$-1\r\n`).
    BulkString(Option<Vec<u8>>),
    /// `*3\r\n...` — array of RESP values.
    Array(Vec<RespValue>),
    /// `*-1\r\n` — null array, e.g. an aborted transaction or a blocking
    /// command that timed out.
    NullArray,
}

impl RespValue {
    /// The error in this reply, if any. Commands such as EXEC succeed as a
    /// whole while individual elements of their reply are errors.
    pub fn first_error(&self) -> Option<&str> {
        match self {
            RespValue::Error(message) => Some(message),
            RespValue::Array(values) => values.iter().find_map(RespValue::first_error),
            _ => None,
        }
    }

    /// Whether the reply as a whole is null.
    pub fn is_null(&self) -> bool {
        matches!(self, RespValue::BulkString(None) | RespValue::NullArray)
    }
}

impl fmt::Display for RespValue {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            RespValue::SimpleString(s) => write!(f, "+{s}"),
            RespValue::Error(s) => write!(f, "-{s}"),
            RespValue::Integer(n) => write!(f, ":{n}"),
            RespValue::BulkString(Some(b)) => {
                write!(f, "${}", String::from_utf8_lossy(b))
            }
            RespValue::BulkString(None) => write!(f, "$nil"),
            RespValue::NullArray => write!(f, "*nil"),
            RespValue::Array(arr) => {
                write!(f, "*[")?;
                for (i, v) in arr.iter().enumerate() {
                    if i > 0 {
                        write!(f, ", ")?;
                    }
                    write!(f, "{v}")?;
                }
                write!(f, "]")
            }
        }
    }
}

// ---------------------------------------------------------------------------
// Decoding (server -> client)
// ---------------------------------------------------------------------------

/// Read one complete RESP value from a stream.
///
/// Returns `(value, bytes_consumed)`. Bytes received beyond the value stay in
/// `reader`. A server can neither make this allocate more than a small multiple
/// of `max_bytes`, nor recurse.
pub async fn read_response<S: AsyncRead>(
    stream: &mut S,
    reader: &mut StreamReader,
    max_bytes: usize,
) -> io::Result<(RespValue, usize)> {
    read_value(stream, reader, max_bytes, true, |_| ()).await
}

/// Like [`read_response`], but discards the content of bulk strings: those in
/// the value are empty. `raw` gets to see the whole reply in parts, as it is on
/// the wire.
pub(crate) async fn read_outcome<S: AsyncRead>(
    stream: &mut S,
    reader: &mut StreamReader,
    max_bytes: usize,
    raw: impl FnMut(&[u8]),
) -> io::Result<(RespValue, usize)> {
    read_value(stream, reader, max_bytes, false, raw).await
}

async fn read_value<S: AsyncRead>(
    stream: &mut S,
    reader: &mut StreamReader,
    max_bytes: usize,
    keep: bool,
    mut raw: impl FnMut(&[u8]),
) -> io::Result<(RespValue, usize)> {
    let mut used = 0;
    // Arrays being read, outermost first, with the number of missing elements.
    let mut open: Vec<(usize, Vec<RespValue>)> = Vec::new();

    loop {
        let line_len = reader.fill_until(stream, b"\r\n", MAX_LINE).await?;
        let header = parse_line(&reader.buffered()[..line_len]);
        raw(&reader.buffered()[..line_len + 2]);
        reader.consume(line_len + 2);
        used += line_len + 2;
        let left = max_bytes
            .checked_sub(used)
            .ok_or_else(|| invalid(format!("reply exceeds {max_bytes} bytes")))?;

        let mut value = match header? {
            Header::Value(value) => value,
            Header::Bulk(len) => {
                if len.saturating_add(2) > left {
                    return Err(invalid(format!("reply exceeds {max_bytes} bytes")));
                }
                let mut data = Vec::new();
                let content = reader.skip(stream, len, |part| {
                    raw(part);
                    if keep {
                        data.extend_from_slice(part);
                    }
                });
                content.await?;
                if reader.take(stream, 2).await? != b"\r\n" {
                    return Err(invalid("bulk string is longer than announced"));
                }
                raw(b"\r\n");
                used += len + 2;
                RespValue::BulkString(Some(data))
            }
            Header::Array(0) => RespValue::Array(Vec::new()),
            Header::Array(count) => {
                if count > left / MIN_VALUE_LEN {
                    return Err(invalid(format!("reply exceeds {max_bytes} bytes")));
                }
                if open.len() == MAX_DEPTH {
                    return Err(invalid("arrays are nested too deeply"));
                }
                open.push((count, Vec::with_capacity(count.min(1024))));
                continue;
            }
        };

        // Add the value to the innermost array. If that completes the array,
        // it is a value of the next one.
        loop {
            let Some((missing, values)) = open.last_mut() else {
                return Ok((value, used));
            };
            values.push(value);
            *missing -= 1;
            if *missing > 0 {
                break;
            }
            value = RespValue::Array(std::mem::take(values));
            open.pop();
        }
    }
}

/// What a line announces.
enum Header {
    /// A complete value.
    Value(RespValue),
    /// A bulk string with this many bytes.
    Bulk(usize),
    /// An array with this many elements.
    Array(usize),
}

fn parse_line(line: &[u8]) -> io::Result<Header> {
    let Some((kind, rest)) = line.split_first() else {
        return Err(invalid("empty line instead of a value"));
    };
    let text = || String::from_utf8_lossy(rest).into_owned();
    let number = || {
        text()
            .parse::<i64>()
            // What is there instead can be part of a stored value.
            .map_err(|e| invalid(format!("bad number: {e}")))
    };
    // A length, or `None` for null.
    let length = || match number()? {
        -1 => Ok(None),
        n => usize::try_from(n)
            .map(Some)
            .map_err(|_| invalid(format!("bad length {n}"))),
    };
    Ok(match kind {
        b'+' => Header::Value(RespValue::SimpleString(text())),
        b'-' => Header::Value(RespValue::Error(text())),
        b':' => Header::Value(RespValue::Integer(number()?)),
        b'$' => match length()? {
            Some(len) => Header::Bulk(len),
            None => Header::Value(RespValue::BulkString(None)),
        },
        b'*' => match length()? {
            Some(count) => Header::Array(count),
            None => Header::Value(RespValue::NullArray),
        },
        _ => return Err(invalid(format!("unknown RESP type byte: 0x{kind:02x}"))),
    })
}

fn invalid(message: impl Into<String>) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, message.into())
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn encode_ping() {
        let encoded = encode_command("PING", &[]);
        assert_eq!(encoded, b"*1\r\n$4\r\nPING\r\n");
    }

    #[test]
    fn encode_set() {
        let encoded = encode_command("SET", &["mykey".into(), "myvalue".into()]);
        assert_eq!(
            encoded,
            b"*3\r\n$3\r\nSET\r\n$5\r\nmykey\r\n$7\r\nmyvalue\r\n"
        );
    }

    #[test]
    fn encode_get() {
        let encoded = encode_command("GET", &["mykey".into()]);
        assert_eq!(encoded, b"*2\r\n$3\r\nGET\r\n$5\r\nmykey\r\n");
    }

    #[test]
    fn encode_empty_arg() {
        let encoded = encode_command("SET", &["key".into(), "".into()]);
        assert_eq!(encoded, b"*3\r\n$3\r\nSET\r\n$3\r\nkey\r\n$0\r\n\r\n");
    }

    #[compio::test]
    async fn a_reply_can_be_kept_as_it_is_on_the_wire() {
        for reply in [
            "+OK\r\n",
            "-ERR no\r\n",
            ":-42\r\n",
            "$-1\r\n",
            "$0\r\n\r\n",
            "$4\r\n\r\n\r\n\r\n",
            "*3\r\n$2\r\nhi\r\n*2\r\n:1\r\n*0\r\n*-1\r\n",
        ] {
            let stream = [reply, "+NEXT\r\n"].concat();
            let mut reader = StreamReader::new();
            let mut raw = Vec::new();
            let read = read_outcome(&mut stream.as_bytes(), &mut reader, 1024, |part| {
                raw.extend(part)
            })
            .await;
            assert_eq!(read.unwrap().1, reply.len());
            assert_eq!(String::from_utf8(raw).unwrap(), reply);
            assert_eq!(reader.buffered(), b"+NEXT\r\n");
        }
    }

    // Async tests using compio runtime.
    #[compio::test]
    async fn decode_simple_string() {
        let data = b"+OK\r\n";
        let mut cursor = &data[..];
        let (val, bytes) = read_response(&mut cursor, &mut StreamReader::new(), 1024)
            .await
            .unwrap();
        assert_eq!(val, RespValue::SimpleString("OK".into()));
        assert_eq!(bytes, 5);
    }

    #[compio::test]
    async fn decode_error() {
        let data = b"-ERR unknown command\r\n";
        let mut cursor = &data[..];
        let (val, _) = read_response(&mut cursor, &mut StreamReader::new(), 1024)
            .await
            .unwrap();
        assert_eq!(val, RespValue::Error("ERR unknown command".into()));
    }

    #[compio::test]
    async fn decode_integer() {
        let data = b":42\r\n";
        let mut cursor = &data[..];
        let (val, _) = read_response(&mut cursor, &mut StreamReader::new(), 1024)
            .await
            .unwrap();
        assert_eq!(val, RespValue::Integer(42));
    }

    #[compio::test]
    async fn decode_negative_integer() {
        let data = b":-1\r\n";
        let mut cursor = &data[..];
        let (val, _) = read_response(&mut cursor, &mut StreamReader::new(), 1024)
            .await
            .unwrap();
        assert_eq!(val, RespValue::Integer(-1));
    }

    #[compio::test]
    async fn decode_bulk_string() {
        let data = b"$6\r\nfoobar\r\n";
        let mut cursor = &data[..];
        let (val, _) = read_response(&mut cursor, &mut StreamReader::new(), 1024)
            .await
            .unwrap();
        assert_eq!(val, RespValue::BulkString(Some(b"foobar".to_vec())));
    }

    #[compio::test]
    async fn decode_null_bulk_string() {
        let data = b"$-1\r\n";
        let mut cursor = &data[..];
        let (val, _) = read_response(&mut cursor, &mut StreamReader::new(), 1024)
            .await
            .unwrap();
        assert_eq!(val, RespValue::BulkString(None));
    }

    #[compio::test]
    async fn decode_empty_bulk_string() {
        let data = b"$0\r\n\r\n";
        let mut cursor = &data[..];
        let (val, _) = read_response(&mut cursor, &mut StreamReader::new(), 1024)
            .await
            .unwrap();
        assert_eq!(val, RespValue::BulkString(Some(vec![])));
    }

    #[compio::test]
    async fn decode_array() {
        // *3\r\n:1\r\n:2\r\n:3\r\n
        let data = b"*3\r\n:1\r\n:2\r\n:3\r\n";
        let mut cursor = &data[..];
        let (val, _) = read_response(&mut cursor, &mut StreamReader::new(), 1024)
            .await
            .unwrap();
        assert_eq!(
            val,
            RespValue::Array(vec![
                RespValue::Integer(1),
                RespValue::Integer(2),
                RespValue::Integer(3),
            ])
        );
    }

    #[compio::test]
    async fn decode_mixed_array() {
        // *2\r\n+OK\r\n$5\r\nhello\r\n
        let data = b"*2\r\n+OK\r\n$5\r\nhello\r\n";
        let mut cursor = &data[..];
        let (val, _) = read_response(&mut cursor, &mut StreamReader::new(), 1024)
            .await
            .unwrap();
        assert_eq!(
            val,
            RespValue::Array(vec![
                RespValue::SimpleString("OK".into()),
                RespValue::BulkString(Some(b"hello".to_vec())),
            ])
        );
    }

    #[compio::test]
    async fn decode_empty_array() {
        let data = b"*0\r\n";
        let mut cursor = &data[..];
        let (val, _) = read_response(&mut cursor, &mut StreamReader::new(), 1024)
            .await
            .unwrap();
        assert_eq!(val, RespValue::Array(vec![]));
    }

    async fn decode(data: &[u8], max_bytes: usize) -> io::Result<(RespValue, usize)> {
        read_response(&mut &data[..], &mut StreamReader::new(), max_bytes).await
    }

    /// Kind and message of the error `data` is rejected with.
    async fn rejection(data: &[u8]) -> (io::ErrorKind, String) {
        let error = decode(data, 1024).await.unwrap_err();
        (error.kind(), error.to_string())
    }

    #[compio::test]
    async fn decode_null_array() {
        let (val, _) = decode(b"*-1\r\n", 1024).await.unwrap();
        assert_eq!(val, RespValue::NullArray);
        assert!(val.is_null());
    }

    #[compio::test]
    async fn decode_nested_arrays() {
        let data = b"*3\r\n*2\r\n:1\r\n*0\r\n*-1\r\n*1\r\n-ERR inner\r\n";
        let (val, bytes) = decode(data, 1024).await.unwrap();
        assert_eq!(bytes, data.len());
        assert_eq!(
            val,
            RespValue::Array(vec![
                RespValue::Array(vec![RespValue::Integer(1), RespValue::Array(vec![])]),
                RespValue::NullArray,
                RespValue::Array(vec![RespValue::Error("ERR inner".into())]),
            ])
        );
        assert_eq!(val.first_error(), Some("ERR inner"));
    }

    #[compio::test]
    async fn rest_stays_buffered() {
        let mut reader = StreamReader::new();
        let mut data = &b"$2\r\nhi\r\n+NEXT\r\n"[..];
        let (_, bytes) = read_response(&mut data, &mut reader, 1024).await.unwrap();
        assert_eq!(bytes, 8);
        assert_eq!(reader.buffered(), b"+NEXT\r\n");
    }

    #[compio::test]
    async fn malformed_replies_are_rejected() {
        for data in [
            &b"\r\n"[..],
            b"?what\r\n",
            b":12x\r\n",
            b":\r\n",
            b"$-2\r\n",
            b"*-2\r\n",
            b"$3\r\nabcde\r\n",
        ] {
            let (kind, message) = rejection(data).await;
            assert_eq!(kind, io::ErrorKind::InvalidData, "{data:?}");
            assert!(!message.contains("12x"), "{message}");
        }
        let (kind, _) = rejection(b"$5\r\nabc").await;
        assert_eq!(kind, io::ErrorKind::UnexpectedEof);
    }

    #[compio::test]
    async fn announced_sizes_are_bounded() {
        for data in [
            "$9223372036854775807\r\n",
            "*9223372036854775807\r\n",
            "*1000\r\n",
            "$1024\r\n",
        ] {
            let (_, message) = rejection(data.as_bytes()).await;
            assert!(message.contains("exceeds 1024 bytes"), "{message}");
        }
        assert!(decode(b"$2\r\nhi\r\n", 8).await.is_ok());
        assert!(decode(b"$2\r\nhi\r\n", 7).await.is_err());
    }

    #[compio::test]
    async fn nesting_is_bounded() {
        let nested = |depth| [b"*1\r\n".repeat(depth), b":1\r\n".to_vec()].concat();
        assert!(decode(&nested(MAX_DEPTH), 1024).await.is_ok());
        let e = decode(&nested(200_000), 1 << 20).await.unwrap_err();
        assert!(e.to_string().contains("nested too deeply"));
    }
}
