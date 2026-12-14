//! RESP2 for the realm store. Requests are flat arrays of binary strings.

use std::io::{self, Read, Write};

use super::{Bytes, Namespace, Reply, dispatch};

// Allow an RPUSH of the entire 4096-event window plus command and key.
// Only recognized save arguments use the namespace-specific image limit.
const MAX_ARGS: usize = 4096 + 2;
const MAX_BULK: usize = 64 * 1024;
const MAX_PAYLOAD: usize = 4096 * 1024 + MAX_BULK;

fn invalid() -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, "invalid store request")
}

fn byte(reader: &mut impl Read) -> io::Result<u8> {
    let mut b = [0];
    reader.read_exact(&mut b)?;
    Ok(b[0])
}

// Check each digit before reading another. Even an unterminated header or a
// run of zeroes must fail in bounded space and time.
fn length(reader: &mut impl Read, marker: u8, limit: usize) -> io::Result<usize> {
    if byte(reader)? != marker {
        return Err(invalid());
    }
    let mut value = 0usize;
    let mut first = true;
    loop {
        match byte(reader)? {
            b'\r' if !first && byte(reader)? == b'\n' => return Ok(value),
            digit @ b'0'..=b'9' if first || value != 0 => {
                value = value * 10 + usize::from(digit - b'0');
                if value > limit {
                    return Err(invalid());
                }
                first = false;
            }
            _ => return Err(invalid()),
        }
    }
}

pub(super) fn command(reader: &mut impl Read, namespace: Namespace) -> io::Result<Vec<Bytes>> {
    let count = length(reader, b'*', MAX_ARGS)?;
    if count == 0 {
        return Err(invalid());
    }
    let mut remaining = MAX_PAYLOAD;
    let mut args = Vec::with_capacity(count);
    for _ in 0..count {
        let bounds = dispatch::save_bounds(&args, count, namespace)
            .map_err(|_| invalid())?
            .unwrap_or(0..MAX_BULK + 1);
        let size = length(reader, b'$', remaining.min(bounds.end - 1))?;
        if size < bounds.start {
            return Err(invalid());
        }
        remaining -= size;
        let mut data = vec![0; size];
        reader.read_exact(&mut data)?;
        let mut end = [0; 2];
        reader.read_exact(&mut end)?;
        if end != *b"\r\n" {
            return Err(invalid());
        }
        args.push(data);
    }
    Ok(args)
}

pub(super) fn reply(writer: &mut impl Write, value: &Reply) -> io::Result<()> {
    match value {
        Reply::Ok => writer.write_all(b"+OK\r\n"),
        Reply::Int(n) => write!(writer, ":{n}\r\n"),
        Reply::Bulk(bytes) => {
            write!(writer, "${}\r\n", bytes.len())?;
            writer.write_all(bytes)?;
            writer.write_all(b"\r\n")
        }
        Reply::Nil => writer.write_all(b"$-1\r\n"),
        Reply::Array(items) => {
            write!(writer, "*{}\r\n", items.len())?;
            for item in items {
                reply(writer, item)?;
            }
            Ok(())
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::BufReader;

    #[test]
    fn fragmented_binary_pipeline_stops_at_each_boundary() {
        let data = b"*3\r\n$3\r\nSET\r\n$0\r\n\r\n$4\r\n\xff\0\r\n\r\n*1\r\n$1\r\nX\r\n";
        for capacity in [1, 3, 128] {
            let mut reader = BufReader::with_capacity(capacity, data.as_slice());
            assert_eq!(
                command(&mut reader, Namespace::Legacy).unwrap(),
                [b"SET".to_vec(), vec![], b"\xff\0\r\n".to_vec()]
            );
            assert_eq!(
                command(&mut reader, Namespace::Legacy).unwrap(),
                [b"X".to_vec()]
            );
        }
    }

    #[test]
    fn rejects_non_bulk_args_bad_lengths_and_truncation() {
        for mut input in [
            b"GET key\r\n".as_slice(),
            b"*0\r\n",
            b"*-1\r\n",
            b"*\r\n",
            b"*01\r\n$0\r\n\r\n",
            b"*1\n$1\r\nX\r\n",
            b"*1\r\n*0\r\n",
            b"*1\r\n:2\r\n",
            b"*1\r\n$-1\r\n",
            b"*1\r\n$+1\r\nX\r\n",
            b"*1\r\n$0\r\n\n\r",
            b"*1\r\n$2\r\nX",
            b"*1\r\n$1\r\nX\r",
            b"*2\r\n$1\r\nX\r\n",
        ] {
            assert!(command(&mut input, Namespace::Legacy).is_err());
        }
    }

    #[test]
    fn refuses_excessive_lengths_before_reading_bodies() {
        for data in [
            format!("*{}\r\n", MAX_ARGS + 1),
            format!("*1\r\n${}\r\n", MAX_BULK + 1),
            format!("*{}", "9".repeat(256)),
            format!("*1\r\n${}", "0".repeat(256)),
        ] {
            let mut input = data.as_bytes();
            assert_eq!(
                command(&mut input, Namespace::Legacy).unwrap_err().kind(),
                io::ErrorKind::InvalidData
            );
            assert!(!input.is_empty());
        }
        let count = MAX_PAYLOAD / MAX_BULK;
        let mut data = format!("*{}\r\n", count + 1).into_bytes();
        for _ in 0..count {
            write!(data, "${MAX_BULK}\r\n").unwrap();
            data.resize(data.len() + MAX_BULK, 0);
            data.extend_from_slice(b"\r\n");
        }
        data.extend_from_slice(b"$1\r\nX\r\n");
        let mut input = data.as_slice();
        assert_eq!(
            command(&mut input, Namespace::Legacy).unwrap_err().kind(),
            io::ErrorKind::InvalidData
        );
        assert!(input.ends_with(b"X\r\n"));
    }

    #[test]
    fn encodes_nested_roster_replies_and_distinct_empty_values() {
        let mut out = vec![];
        reply(
            &mut out,
            &Reply::Array(vec![
                Reply::Ok,
                Reply::Int(i64::MIN),
                Reply::Array(vec![Reply::Nil, Reply::Bulk(b"\0\xff\r\n".to_vec())]),
                Reply::Bulk(vec![]),
                Reply::Array(vec![]),
            ]),
        )
        .unwrap();
        assert_eq!(out, b"*5\r\n+OK\r\n:-9223372036854775808\r\n*2\r\n$-1\r\n$4\r\n\0\xff\r\n\r\n$0\r\n\r\n*0\r\n");
    }
}
