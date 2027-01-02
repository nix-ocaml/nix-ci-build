//! Check the entry count before ZipArchive allocates its index. Its public
//! len() is only available after indexing, and counts distinct names.
use anyhow::{Context, Result, ensure};
use std::{
    fs::File,
    io::{Read, Seek, SeekFrom},
};

pub(super) fn entry_count(file: &mut File) -> Result<usize> {
    // The end record has a fixed 22-byte header and a u16-sized comment.
    let len = file.metadata()?.len();
    let mut tail = vec![0; len.min(22 + u16::MAX as u64) as usize];
    let start = file.seek(SeekFrom::End(-(tail.len() as i64)))?;
    file.read_exact(&mut tail)?;
    let i = tail
        .windows(22)
        .rposition(|b| b.starts_with(b"PK\x05\x06"))
        .context("Missing ZIP directory")?;
    let end = &tail[i..];
    let offset = start + i as u64;
    ensure!(
        end.len() == 22 + u16::from_le_bytes(end[20..22].try_into()?) as usize,
        "Invalid ZIP comment"
    );
    ensure!(end[8..10] == end[10..12], "Inconsistent ZIP counts");
    let count = u16::from_le_bytes(end[10..12].try_into()?);
    let mut locator = [0; 20];
    if offset >= 20 {
        file.seek(SeekFrom::Start(offset - 20))?;
        file.read_exact(&mut locator)?;
    }
    // A ZIP64 locator points at a variable-length end record. Read only
    // its fixed header, regardless of the advertised extension size.
    let (count, size) = if locator.starts_with(b"PK\x06\x07") {
        let pos = u64::from_le_bytes(locator[8..16].try_into()?);
        let mut record = [0; 56];
        ensure!(
            locator[4..8] == [0; 4]
                && locator[16..] == 1u32.to_le_bytes()
                && pos.saturating_add(56) <= offset - 20,
            "Invalid ZIP64 locator"
        );
        file.seek(SeekFrom::Start(pos))?;
        file.read_exact(&mut record)?;
        let n = u64::from_le_bytes(record[32..40].try_into()?);
        ensure!(
            record.starts_with(b"PK\x06\x06")
                && u64::from_le_bytes(record[4..12].try_into()?) == offset - pos - 32
                && record[16..24] == [0; 8]
                && record[24..32] == record[32..40]
                && (count == u16::MAX || count as u64 == n),
            "Invalid ZIP64 directory"
        );
        (n, u64::from_le_bytes(record[40..48].try_into()?))
    } else {
        ensure!(end[4..8] == [0; 4], "Invalid ZIP directory");
        (
            count as u64,
            u32::from_le_bytes(end[12..16].try_into()?) as u64,
        )
    };
    // Every central header takes at least 46 bytes, even before its name.
    ensure!(
        count <= 100_000 && count * 46 <= size && size <= offset,
        "Invalid ZIP entry count"
    );
    Ok(count as usize)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;
    use zip::{ZipArchive, ZipWriter, write::SimpleFileOptions};

    fn example(zip64: bool) -> Result<File> {
        let mut zip = ZipWriter::new(tempfile::tempfile()?);
        zip.start_file("report", SimpleFileOptions::default())?;
        if zip64 {
            zip.set_zip64_comment(Some(""));
        } else {
            zip.set_comment("x".repeat(u16::MAX as usize));
        }
        let mut file = zip.finish()?;
        if zip64 {
            // Force the ZIP32 counts to use the ZIP64 sentinel.
            file.seek(SeekFrom::End(-14))?;
            file.write_all(&[0xff; 4])?;
        }
        Ok(file)
    }

    #[test]
    fn accepts_zip32_with_max_comment_and_zip64() -> Result<()> {
        for zip64 in [false, true] {
            let mut file = example(zip64)?;
            assert_eq!(entry_count(&mut file)?, 1);
            file.rewind()?;
            assert_eq!(ZipArchive::new(file)?.len(), 1);
        }
        Ok(())
    }

    #[test]
    fn rejects_over_limit_and_invalid_zip64_metadata() -> Result<()> {
        let mut file = example(true)?;
        // A sparse file leaves room for 100,001 minimum-size directory records.
        let mut footer = [0; 98];
        file.seek(SeekFrom::End(-98))?;
        file.read_exact(&mut footer)?;
        const SIZE: u64 = 100_001 * 46;
        footer[40..48].copy_from_slice(&SIZE.to_le_bytes());
        footer[48..56].fill(0);
        footer[64..72].copy_from_slice(&SIZE.to_le_bytes());
        for n in [u64::MAX, 100_001, 100_000] {
            footer[24..40].copy_from_slice(&n.to_le_bytes().repeat(2));
            file.seek(SeekFrom::Start(SIZE))?;
            file.write_all(&footer)?;
            assert_eq!(entry_count(&mut file).is_ok(), n == 100_000);
        }
        file.seek(SeekFrom::End(-34))?;
        file.write_all(&u64::MAX.to_le_bytes())?;
        assert!(entry_count(&mut file).is_err());
        Ok(())
    }
}
