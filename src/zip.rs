//! Папка для браузера: .zip без сжатия, который собирается на лету. Размер известен заранее, поэтому браузер видит прогресс.

use std::io::Result;
use std::time::{SystemTime, UNIX_EPOCH};

use crc32fast::Hasher;
use hyper::body::Bytes;

use crate::server::Download;

const BIG: u64 = u32::MAX as u64;

/// Дата и время в формате zip, по Гринвичу.
fn dos_time(seconds: u64) -> [u16; 2] {
    // Дни с 1 марта: високосный день оказывается последним в году.
    let days = seconds / 86400 + 719_468;
    let era_day = days % 146_097;
    let year_of_era = (era_day - era_day / 1460 + era_day / 36524 - era_day / 146_096) / 365;
    let day_of_year = era_day - (365 * year_of_era + year_of_era / 4 - year_of_era / 100);
    let shifted = (5 * day_of_year + 2) / 153;
    let (day, month) = (day_of_year - (153 * shifted + 2) / 5 + 1, if shifted < 10 { shifted + 3 } else { shifted - 9 });
    let year = days / 146_097 * 400 + year_of_era + (month <= 2) as u64;
    let time = seconds % 86400;
    [(time / 3600) << 11 | (time / 60 % 60) << 5 | time % 60 / 2, year.clamp(1980, 2107).saturating_sub(1980) << 9 | month << 5 | day].map(|v| v as u16)
}

/// Числа подряд, младшим байтом вперёд.
macro_rules! bytes { ($($value:expr),* $(,)?) => {{ let mut out: Vec<u8> = Vec::new(); $(out.extend_from_slice(&$value.to_le_bytes());)* out }} }

fn small(value: u64) -> u32 { value.min(BIG) as u32 }

/// Служебные части архива. Размеры больше 4 ГБ записываются по правилам ZIP64.
struct Writer { offset: u64, start: u64, directory: Vec<u8>, count: u64, time: [u16; 2] }

impl Writer {
    fn new() -> Writer {
        let now = SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default().as_secs();
        Writer { offset: 0, start: 0, directory: Vec::new(), count: 0, time: dos_time(now) }
    }

    /// Общая часть двух заголовков. 0x0808: имя в UTF-8, контрольная сумма — после данных.
    fn header(&self, size: u64, crc: u32, name: &str, extra: &[u8]) -> Vec<u8> {
        let version: u16 = if extra.is_empty() { 20 } else { 45 };
        bytes![version, 0x0808u16, 0u16, self.time[0], self.time[1], crc, small(size), small(size), name.len() as u16, extra.len() as u16]
    }

    fn before(&mut self, name: &str, size: u64) -> Vec<u8> {
        let extra = if size >= BIG { bytes![1u16, 16u16, size, size] } else { Vec::new() };
        let mut out = bytes![0x0403_4b50u32];
        out.extend(self.header(size, 0, name, &extra));
        out.extend_from_slice(name.as_bytes());
        out.extend(extra);
        self.start = self.offset;
        self.offset += out.len() as u64 + size;
        out
    }

    fn after(&mut self, name: &str, size: u64, crc: u32) -> Vec<u8> {
        let out = if size >= BIG { bytes![0x0807_4b50u32, crc, size, size] } else { bytes![0x0807_4b50u32, crc, size as u32, size as u32] };
        self.offset += out.len() as u64;
        let mut extra = if size >= BIG { bytes![size, size] } else { Vec::new() };
        if self.start >= BIG { extra.extend(bytes![self.start]) }
        if !extra.is_empty() { extra = [bytes![1u16, extra.len() as u16], extra].concat() }
        self.directory.extend(bytes![0x0201_4b50u32, 45u16]);
        self.directory.extend(self.header(size, crc, name, &extra));
        self.directory.extend(bytes![0u16, 0u16, 0u16, 0u32, small(self.start)]);
        self.directory.extend_from_slice(name.as_bytes());
        self.directory.extend(extra);
        self.count += 1;
        out
    }

    fn end(&mut self) -> Vec<u8> {
        let (at, length, count) = (self.offset, self.directory.len() as u64, self.count);
        let mut out = std::mem::take(&mut self.directory);
        if at >= BIG || length >= BIG || count >= 0xffff {
            out.extend(bytes![0x0606_4b50u32, 44u64, 45u16, 45u16, 0u32, 0u32, count, count, length, at]);
            out.extend(bytes![0x0706_4b50u32, 0u32, at + length, 1u32]);
        }
        let short = count.min(0xffff) as u16;
        out.extend(bytes![0x0605_4b50u32, 0u16, 0u16, short, short, small(length), small(at), 0u16]);
        self.offset += out.len() as u64;
        out
    }
}

/// Размер готового архива.
pub fn length(files: &[(String, u64)]) -> u64 {
    let mut writer = Writer::new();
    for (name, size) in files { writer.before(name, *size); writer.after(name, *size, 0); }
    writer.end();
    writer.offset
}

struct Current { name: String, size: u64, left: u64, crc: Hasher }

pub struct Archive { download: Download, files: std::vec::IntoIter<(String, u64)>, writer: Writer, current: Option<Current>, ended: bool }

impl Archive {
    pub fn new(mut download: Download) -> Archive {
        let files = std::mem::take(&mut download.files);
        download.expect(length(&files) - download.size);
        Archive { download, files: files.into_iter(), writer: Writer::new(), current: None, ended: false }
    }

    pub async fn next(&mut self) -> Option<Result<Bytes>> {
        if let Some(file) = &mut self.current && file.left > 0 {
            let chunk = self.download.read(file.left).await;
            if let Ok(chunk) = &chunk { file.left -= chunk.len() as u64; file.crc.update(chunk) }
            return Some(chunk);
        }
        let out = if let Some(file) = self.current.take() {
            self.writer.after(&file.name, file.size, file.crc.finalize())
        } else if let Some((name, size)) = self.files.next() {
            let out = self.writer.before(&name, size);
            self.current = Some(Current { name, size, left: size, crc: Hasher::new() });
            out
        } else if !self.ended {
            self.ended = true;
            self.writer.end()
        } else { return None };
        self.download.added(out.len() as u64);
        Some(Ok(out.into()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dates() {
        assert_eq!(dos_time(1_709_210_096), [12 << 11 | 34 << 5 | 28, 44 << 9 | 2 << 5 | 29]); // 29.02.2024 12:34:56
        assert_eq!(dos_time(1_798_588_800)[1], 46 << 9 | 12 << 5 | 30);
    }

    /// Файл с дырами вместо данных: читатель видит архив больше 4 ГБ, на диске он почти ничего не занимает.
    #[test]
    fn huge_archive_is_readable() {
        use std::io::{Seek, SeekFrom, Write};
        let files: Vec<(String, u64)> = [("a.bin", 5 << 30), ("вложенная/б.txt", 0), ("c.bin", 7)].map(|(n, s)| (n.to_owned(), s)).into();
        let path = std::env::temp_dir().join(format!("landrop-zip-{}", std::process::id()));
        let mut out = std::fs::File::create_new(&path).unwrap();
        let mut writer = Writer::new();
        for (name, size) in &files {
            out.write_all(&writer.before(name, *size)).unwrap();
            out.seek(SeekFrom::Current(*size as i64)).unwrap();
            out.write_all(&writer.after(name, *size, 0)).unwrap();
        }
        out.write_all(&writer.end()).unwrap();
        assert_eq!(out.stream_position().unwrap(), length(&files));
        let mut archive = zip::ZipArchive::new(std::fs::File::open(&path).unwrap()).unwrap();
        let read: Vec<_> = (0..archive.len()).map(|i| { let f = archive.by_index_raw(i).unwrap(); (f.name().unwrap().into_owned(), f.size()) }).collect();
        std::fs::remove_file(path).unwrap();
        assert_eq!(read, files);
    }
}
