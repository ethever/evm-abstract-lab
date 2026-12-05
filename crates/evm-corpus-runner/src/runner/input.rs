//! Read one materialized worklist in a single DuckDB transaction. COPY FORMAT BLOB
//! concatenates the projected bytes without quoting, delimiters, or hex expansion.
use std::{
    io::{self, BufRead, BufReader, Read},
    path::Path,
    process::{Command, Stdio},
};

fn quoted_table(table: &str) -> Result<String, String> {
    let mut parts = Vec::new();
    for part in table.split('.') {
        if part.is_empty() || part.contains('\0') || parts.len() == 3 {
            return Err("expected a table name, optionally qualified by schema and catalog".into());
        }
        parts.push(format!("\"{}\"", part.replace('"', "\"\"")));
    }
    Ok(parts.join("."))
}

fn copy_statement(
    table: &str,
    limit: Option<u64>,
    from_rowid: Option<u64>,
) -> Result<String, String> {
    let table = quoted_table(table)?;
    // A frozen materialized table can continue after a verified historical prefix.
    let table = match from_rowid {
        Some(rowid) => format!("(SELECT code_hash, bytecode FROM {table} WHERE rowid >= {rowid})"),
        None => table,
    };
    // Rank only hashes for a deterministic sample. The unconstrained path is a
    // single scan with no sort, aggregation, or application-level result cache.
    let selection = limit.map_or_else(String::new, |n| {
        format!(" SEMI JOIN (SELECT DISTINCT coalesce(code_hash, error('unexpected NULL code_hash')) AS code_hash FROM {table} ORDER BY code_hash LIMIT {n}) picked USING (code_hash)")
    });
    // DuckDB otherwise retains scanned database blocks up to a host-sized
    // buffer pool, competing directly with the decompilers for memory.
    Ok(format!(
        "SET threads = 1; SET memory_limit = '256MiB'; COPY (SELECT CASE
            WHEN code_hash IS NULL OR octet_length(code_hash) <> 32 THEN error('expected a 32-byte code_hash')
            WHEN bytecode IS NULL OR octet_length(bytecode) = 0 THEN error('expected a nonempty runtime')
            ELSE code_hash || unhex(lpad(hex(octet_length(bytecode)::UINTEGER), 8, '0')) || bytecode
         END FROM {table}{selection}) TO '/dev/stdout' (FORMAT BLOB);"
    ))
}

fn read_frame(reader: &mut impl BufRead) -> io::Result<Option<([u8; 32], Vec<u8>)>> {
    if reader.fill_buf()?.is_empty() {
        return Ok(None);
    }
    let mut hash = [0; 32];
    let mut length = [0; 4];
    reader.read_exact(&mut hash)?;
    reader.read_exact(&mut length)?;
    let length = u32::from_be_bytes(length) as usize;
    if length == 0 {
        return Err(io::Error::new(io::ErrorKind::InvalidData, "empty runtime"));
    }

    // Reserve ordinary runtimes once. An implausibly large or damaged header
    // should only consume memory as bytes arrive. Historical runtime lengths
    // need not satisfy the current deployment limit.
    let mut code = Vec::with_capacity(length.min(64 * 1024));
    reader.take(length as u64).read_to_end(&mut code)?;
    if code.len() != length {
        return Err(io::Error::new(
            io::ErrorKind::UnexpectedEof,
            "truncated runtime",
        ));
    }
    Ok(Some((hash, code)))
}

pub(super) fn scan(
    duckdb: &Path,
    database: &Path,
    table: &str,
    limit: Option<u64>,
    from_rowid: Option<u64>,
    mut visit: impl FnMut([u8; 32], Vec<u8>) -> Result<(), String>,
) -> Result<u64, String> {
    let sql = copy_statement(table, limit, from_rowid)?;
    let db = database
        .canonicalize()
        .map_err(|e| format!("{}: {e}", database.display()))?;
    let mut child = Command::new(duckdb)
        .args(["-init", "/dev/null", "-batch", "-bail", "-readonly"])
        .arg(db)
        .arg("-c")
        .arg(sql)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::inherit())
        .spawn()
        .map_err(|e| format!("cannot start {}: {e}", duckdb.display()))?;

    let mut reader =
        BufReader::with_capacity(256 * 1024, child.stdout.take().expect("piped stdout"));
    let mut rows = 0;
    let result = loop {
        match read_frame(&mut reader) {
            Ok(Some((hash, code))) => {
                if let Err(e) = visit(hash, code) {
                    break Err(e);
                }
                rows += 1;
            }
            Ok(None) => break Ok(()),
            Err(e) => break Err(format!("invalid DuckDB frame after {rows} rows: {e}")),
        }
    };
    drop(reader);
    if result.is_err() {
        let _ = child.kill();
    }
    let status = child
        .wait()
        .map_err(|e| format!("waiting for DuckDB: {e}"))?;
    result?;
    if !status.success() {
        return Err(format!("DuckDB input failed after {rows} rows ({status})"));
    }
    Ok(rows)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Cursor;

    #[test]
    fn binary_frames_do_not_consume_the_next_record() {
        let mut bytes = Vec::new();
        for (hash, code) in [([0x11; 32], &[0, 10, 255][..]), ([0x22; 32], &[13][..])] {
            bytes.extend(hash);
            bytes.extend((code.len() as u32).to_be_bytes());
            bytes.extend(code);
        }
        let mut reader = BufReader::with_capacity(2, Cursor::new(bytes));
        assert_eq!(
            read_frame(&mut reader).unwrap(),
            Some(([0x11; 32], vec![0, 10, 255]))
        );
        assert_eq!(
            read_frame(&mut reader).unwrap(),
            Some(([0x22; 32], vec![13]))
        );
        assert_eq!(read_frame(&mut reader).unwrap(), None);
    }

    #[test]
    fn partial_header_and_body_cannot_end_the_scan_successfully() {
        assert!(read_frame(&mut Cursor::new([1; 33])).is_err());
        let mut frame = vec![0; 32];
        frame.extend(u32::MAX.to_be_bytes());
        frame.extend([1, 2]);
        assert_eq!(
            read_frame(&mut Cursor::new(frame)).unwrap_err().kind(),
            io::ErrorKind::UnexpectedEof
        );
        assert!(read_frame(&mut Cursor::new([0; 36])).is_err());
    }

    #[test]
    fn table_is_always_an_identifier() {
        assert_eq!(
            quoted_table("main.a\"; SELECT 1; --").unwrap(),
            "\"main\".\"a\"\"; SELECT 1; --\""
        );
        assert!(quoted_table("schema..table").is_err());
        assert!(quoted_table("a\0b").is_err());
    }

    #[cfg(unix)]
    #[test]
    fn failed_source_is_not_an_empty_worklist() {
        let dir = std::env::temp_dir();
        let err = scan(Path::new("false"), &dir, "runtime", None, None, |_, _| {
            Ok(())
        })
        .unwrap_err();
        assert!(err.contains("DuckDB input failed"));
    }
}
