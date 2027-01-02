use std::io::{self, Read, Seek, SeekFrom};
use std::path::Path;

const HEADER_SIZE: usize = 60;

pub struct Archive {
    data: Vec<u8>,
    members: Vec<(String, u64, usize)>,
}

pub fn read(path: &Path) -> io::Result<Archive> {
    let mut data = Vec::new();
    std::fs::File::open(path)?.read_to_end(&mut data)?;
    if data.len() < 8 {
        return Err(invalid_archive());
    }
    let thin = &data[..8] == b"!<thin>!";
    let normal = &data[..8] == b"!<arch>\n";
    if !thin && !normal {
        return Err(invalid_archive());
    }

    let mut members = Vec::new();
    let mut string_table = Vec::new();
    let mut offset = 8;
    while offset + HEADER_SIZE <= data.len() {
        let header = &data[offset..offset + HEADER_SIZE];
        let raw_name = String::from_utf8_lossy(&header[..16]).trim_end().to_string();
        if raw_name.starts_with("#1/") {
            return Err(io::Error::new(
                io::ErrorKind::Unsupported,
                "BSD extended-name archives are not supported",
            ));
        }
        let size = parse_decimal(header[48..58].trim_ascii())?;
        let content_offset = offset + HEADER_SIZE;
        let content_size = usize::try_from(size).map_err(|_| invalid_archive())?;
        if content_offset.checked_add(content_size).map(|end| end > data.len()) != Some(false) {
            return Err(io::Error::new(
                io::ErrorKind::UnexpectedEof,
                "truncated archive member",
            ));
        }
        if raw_name == "//" {
            string_table.extend_from_slice(&data[content_offset..content_offset + content_size]);
        } else if raw_name != "/" && raw_name != "/SYM64/" && raw_name != "__.SYMDEF" {
            let name = if raw_name.starts_with('/')
                && raw_name[1..].bytes().all(|byte| byte.is_ascii_digit())
            {
                let table_offset = raw_name[1..].parse::<usize>().map_err(|_| invalid_archive())?;
                let entry = string_table.get(table_offset..).ok_or_else(invalid_archive)?;
                let end = entry.iter().position(|byte| *byte == b'\n').unwrap_or(entry.len());
                let mut entry = &entry[..end];
                if entry.last() == Some(&b'/') {
                    entry = &entry[..entry.len() - 1];
                }
                String::from_utf8(entry.to_vec()).map_err(|_| invalid_archive())?
            } else {
                raw_name.strip_suffix('/').unwrap_or(&raw_name).to_string()
            };
            members.push((name, content_offset as u64, content_size));
        }
        let aligned = content_size + content_size % 2;
        offset = match content_offset.checked_add(aligned) {
            Some(next) => next,
            None => return Err(invalid_archive()),
        };
    }
    Ok(Archive { data, members })
}

impl Archive {
    pub fn names(&self) -> Vec<&str> {
        self.members.iter().map(|(name, _, _)| name.as_str()).collect()
    }

    pub fn read_member(&self, name: &str) -> Option<&[u8]> {
        self.members
            .iter()
            .find(|(member_name, _, _)| member_name == name)
            .map(|(_, offset, size)| {
                let start = usize::try_from(*offset).expect("archive offset fits usize");
                &self.data[start..start + *size]
            })
    }
}

fn parse_decimal(bytes: &[u8]) -> io::Result<u64> {
    let mut value = 0u64;
    for byte in bytes {
        if !byte.is_ascii_digit() {
            return Err(invalid_archive());
        }
        value = value
            .checked_mul(10)
            .and_then(|value| value.checked_add(u64::from(byte - b'0')))
            .ok_or_else(invalid_archive)?;
    }
    Ok(value)
}

fn invalid_archive() -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, "invalid ar archive")
}

#[allow(dead_code)]
fn _unused_seek(_seek: &mut impl Seek) -> io::Result<u64> {
    _seek.seek(SeekFrom::Current(0))
}
