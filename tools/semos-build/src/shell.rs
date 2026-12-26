use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::process::Command;

pub fn quote_if_needed(value: &str) -> String {
    let needs_quotes =
        value.is_empty() || value.chars().any(|character| !is_shlex_safe(character));
    if !needs_quotes {
        return String::from(value);
    }

    let mut quoted = String::with_capacity(value.len() + 2);
    quoted.push('\'');
    for character in value.chars() {
        if character == '\'' {
            quoted.push_str("'\"'\"'");
        } else {
            quoted.push(character);
        }
    }
    quoted.push('\'');
    quoted
}

fn is_shlex_safe(character: char) -> bool {
    character.is_ascii_alphanumeric()
        || matches!(
            character,
            '_' | '@' | '%' | '+' | '=' | ':' | ',' | '.' | '/' | '-'
        )
}

pub fn shlex_join(values: &[impl AsRef<str>]) -> String {
    values
        .iter()
        .map(|value| quote_if_needed(value.as_ref()))
        .collect::<Vec<_>>()
        .join(" ")
}

pub fn shlex_split(line: &str) -> Result<Vec<String>, String> {
    let mut words = Vec::new();
    let mut word = String::new();
    let mut has_word = false;
    let mut quote = None;
    let mut escaped = false;
    let mut characters = line.chars().peekable();

    while let Some(character) = characters.next() {
        if escaped {
            if character == '\n' {
                return Err(String::from("escaped newline"));
            }
            word.push(character);
            escaped = false;
            continue;
        }
        match character {
            '\\' if quote != Some('\'') => {
                escaped = true;
                has_word = true;
            }
            '\'' | '"' if quote.is_none() => {
                quote = Some(character);
                has_word = true;
            }
            character if Some(character) == quote => quote = None,
            '\t' | ' ' | '\n' if quote.is_none() => {
                if has_word {
                    words.push(std::mem::take(&mut word));
                    has_word = false;
                }
            }
            _ => {
                word.push(character);
                has_word = true;
            }
        }
    }
    if escaped || quote.is_some() {
        return Err(String::from("unterminated quoted text"));
    }
    if has_word {
        words.push(word);
    }
    Ok(words)
}

pub trait ArgExt {
    fn os(self) -> OsString;
}

impl ArgExt for String {
    fn os(self) -> OsString {
        OsString::from(self)
    }
}

impl ArgExt for &str {
    fn os(self) -> OsString {
        OsString::from(self)
    }
}

impl ArgExt for PathBuf {
    fn os(self) -> OsString {
        self.into_os_string()
    }
}

impl ArgExt for &Path {
    fn os(self) -> OsString {
        self.as_os_str().to_owned()
    }
}

pub fn command(program: &str, arguments: &[impl AsRef<str>]) -> Command {
    let mut command = Command::new(program);
    for argument in arguments {
        command.arg(argument.as_ref());
    }
    command
}
