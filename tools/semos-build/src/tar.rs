use std::io;
use std::os::unix::fs::PermissionsExt;
use std::path::Path;

const BLOCK: usize = 512;
const RECORD_SIZE: usize = 10240;

pub struct Header {
    path: String,
    size: u64,
    mode: u32,
    directory: bool,
}

impl Header {
    pub fn file(path: impl Into<String>, size: u64, mode: u32) -> Self {
        Self {
            path: path.into(),
            size,
            mode,
            directory: false,
        }
    }

    pub fn directory(path: impl Into<String>, mode: u32) -> Self {
        Self {
            path: path.into(),
            size: 0,
            mode,
            directory: true,
        }
    }

    pub fn path(&self) -> &str {
        &self.path
    }

    pub fn size(&self) -> u64 {
        self.size
    }

    pub fn mode(&self) -> u32 {
        self.mode
    }

    pub fn is_directory(&self) -> bool {
        self.directory
    }
}

pub struct Writer<W> {
    output: W,
    bytes_written: usize,
}

impl<W: io::Write> Writer<W> {
    pub fn new(output: W) -> Self {
        Self {
            output,
            bytes_written: 0,
        }
    }

    pub fn append(&mut self, header: Header, data: &[u8]) -> io::Result<()> {
        if header.directory {
            if header.size != 0 || !data.is_empty() {
                return Err(io::Error::new(io::ErrorKind::InvalidInput, "directory data"));
            }
        } else if usize::try_from(header.size)
            .map_err(|error| io::Error::new(io::ErrorKind::InvalidInput, error))
            .map(|size| size != data.len())?
        {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "header size does not match data",
            ));
        }

        let original_name = header.path.clone();
        let mut name = original_name.clone();
        let prefix = if name.len() > 100 {
            split_ustar_name(&name)
                .map(|(head, tail)| {
                    name = tail;
                    head
                })
                .unwrap_or_default()
        } else {
            String::new()
        };
        if name.len() > 100 {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!("tar entry name exceeds USTAR limit: {name} ({prefix})"),
            ));
        }
        if header.directory && !name.ends_with('/') {
            name.push('/');
        }

        let mut record = [0; BLOCK];
        record[..name.len()].copy_from_slice(name.as_bytes());
        let typeflag = if header.directory { b'5' } else { b'0' };
        record[156] = typeflag;
        write_octal(&mut record[100..108], u64::from(header.mode));
        write_octal(&mut record[108..116], 0);
        write_octal(&mut record[116..124], 0);
        write_octal(&mut record[124..136], header.size);
        write_octal(&mut record[136..148], 0);
        record[257..263].copy_from_slice(b"ustar\x00");
        record[263..265].copy_from_slice(b"00");
        record[345..345 + prefix.len()].copy_from_slice(prefix.as_bytes());
        record[148..156].fill(b' ');
        let sum: u32 = record.iter().map(|byte| u32::from(*byte)).sum();
        record[148..155].copy_from_slice(format!("{sum:06o}\0").as_bytes());
        record[155] = b' ';

        self.output.write_all(&record)?;
        self.bytes_written += BLOCK;

        if !header.directory {
            self.output.write_all(data)?;
            let padding = (BLOCK - data.len() % BLOCK) % BLOCK;
            self.output.write_all(&[0; BLOCK][..padding])?;
            self.bytes_written += data.len() + padding;
        }
        Ok(())
    }

    pub fn finish(mut self) -> io::Result<W> {
        self.output.write_all(&[0; BLOCK * 2])?;
        self.bytes_written += BLOCK * 2;
        let padding = match RECORD_SIZE - self.bytes_written % RECORD_SIZE {
            0 => 0,
            count => count,
        };
        if padding > 0 {
            self.output.write_all(&vec![0; padding])?;
        }
        self.output.flush()?;
        Ok(self.output)
    }
}

fn split_ustar_name(name: &str) -> Option<(String, String)> {
    let components = name.split('/').collect::<Vec<_>>();
    (1..components.len()).find_map(|index| {
        let prefix = components[..index].join("/");
        let suffix = components[index..].join("/");
        (prefix.len() <= 155 && suffix.len() <= 100).then_some((prefix, suffix))
    })
}

pub fn archive_from_path(path: &Path, repository_root: &Path) -> io::Result<Header> {
    let metadata = std::fs::metadata(path)?;
    let name = path
        .strip_prefix(repository_root)
        .map_err(|error| {
            io::Error::new(
                io::ErrorKind::InvalidInput,
                format!("{} is outside repository: {}", path.display(), error),
            )
        })?
        .to_string_lossy()
        .into_owned();
    archive_from_metadata(path, name, &metadata)
}

fn archive_from_metadata(path: &Path, name: String, metadata: &std::fs::Metadata) -> io::Result<Header> {
    let mode = metadata.permissions().mode();
    if metadata.is_dir() {
        Ok(Header::directory(name, mode))
    } else if metadata.is_file() {
        Ok(Header::file(name, metadata.len(), mode))
    } else {
        Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("unsupported file type: {}", path.display()),
        ))
    }
}

pub struct Entry {
    header: Header,
    data: Vec<u8>,
}

impl Entry {
    pub fn header(&self) -> &Header {
        &self.header
    }

    pub fn data(&self) -> &[u8] {
        &self.data
    }
}

pub struct Reader<'a> {
    input: &'a [u8],
    position: usize,
}

impl<'a> Reader<'a> {
    pub fn new(input: &'a [u8]) -> io::Result<Self> {
        Self::at(input, 0)
    }

    fn at(input: &'a [u8], position: usize) -> io::Result<Self> {
        Ok(Self { input, position })
    }

    fn read_header(&mut self) -> io::Result<Option<Header>> {
        if self.position + BLOCK > self.input.len() {
            return Err(io::Error::new(
                io::ErrorKind::UnexpectedEof,
                "truncated tar entry",
            ));
        }
        let record = &self.input[self.position..self.position + BLOCK];
        self.position += BLOCK;
        if record.iter().all(|byte| *byte == 0) {
            return Ok(None);
        }
        let name_end = record[..100].iter().position(|byte| *byte == 0).unwrap_or(100);
        let name = String::from_utf8_lossy(&record[..name_end]).into_owned();
        let size = parse_octal(&record[124..136]);
        let mode = parse_octal(&record[100..108]) as u32;
        let directory = record[156] == b'5';
        Ok(Some(if directory {
            Header::directory(name, mode)
        } else {
            Header::file(name, size, mode)
        }))
    }
}

impl<'a> Iterator for Reader<'a> {
    type Item = io::Result<Entry>;

    fn next(&mut self) -> Option<Self::Item> {
        match self.read_header() {
            Err(error) => Some(Err(error)),
            Ok(None) => None,
            Ok(Some(header)) => {
                let start = self.position;
                let Some(size) = usize::try_from(header.size()).ok() else {
                    return Some(Err(io::Error::new(
                        io::ErrorKind::InvalidInput,
                        "entry size overflow",
                    )));
                };
                let Some(end) = start.checked_add(size) else {
                    return Some(Err(io::Error::new(
                        io::ErrorKind::InvalidInput,
                        "entry size overflow",
                    )));
                };
                if end > self.input.len() {
                    return Some(Err(io::Error::new(
                        io::ErrorKind::UnexpectedEof,
                        "truncated tar entry data",
                    )));
                }
                self.position = end + (BLOCK - end % BLOCK) % BLOCK;
                Some(Ok(Entry {
                    header,
                    data: self.input[start..end].to_vec(),
                }))
            }
        }
    }
}

fn write_octal(destination: &mut [u8], mut value: u64) {
    let mut digits = [0u8; 24];
    let mut count = 0;
    if value == 0 {
        digits[0] = 0;
        count = 1;
    }
    while value > 0 && count < digits.len() {
        digits[count] = (value & 7) as u8;
        value >>= 3;
        count += 1;
    }
    let mut index = destination.len() - 1;
    if index == 0 {
        return;
    }
    destination[index] = 0;
    let mut digit_index = 0;
    while digit_index < count && index > 0 {
        index -= 1;
        destination[index] = b'0' + digits[digit_index];
        digit_index += 1;
    }
    while index > 0 {
        index -= 1;
        destination[index] = b'0';
    }
}

fn parse_octal(bytes: &[u8]) -> u64 {
    bytes
        .iter()
        .filter_map(|byte| {
            (b'0'..=b'7').contains(byte).then(|| u64::from(byte - b'0'))
        })
        .fold(0, |value, digit| (value << 3) | digit)
}
