fn normalize_newlines(text: &str) -> String {
    text.replace("\r\n", "\n")
}

pub fn macro_prelude_source(input: &str) -> Vec<u8> {
    let text = normalize_newlines(input);
    let line_ending = "\n";
    let file_ended_with_newline = text.ends_with(line_ending);
    let mut lines: Vec<String> = text.split('\n').map(str::to_owned).collect();
    if file_ended_with_newline {
        lines.pop();
    }
    for index in 0..lines.len() {
        let trimmed = lines[index].trim_start();
        if trimmed != "extern crate alloc;" {
            continue;
        }
        let start = lines[index].len() - trimmed.len();
        let context_start = index.saturating_sub(4);
        let uses_macro_use = lines[context_start..index]
            .iter()
            .any(|line| line.contains("#[macro_use]"));
        if !uses_macro_use {
            let prefix = lines[index][..start].to_owned();
            let mut output: Vec<u8> = Vec::new();
            for (position, line) in lines.iter().enumerate() {
                if position == index {
                    output.extend_from_slice(format!("{prefix}#[macro_use]{newline}{prefix}extern crate alloc;{newline}", newline = line_ending).as_bytes());
                } else {
                    let line = rewrite_replacing_line_ending(line, &line_ending);
                    output.extend_from_slice(line.as_bytes());
                }
                if (position + 1 != lines.len() || file_ended_with_newline) && position != index {
                    output.push(b'\n');
                }
            }
            return output;
        }
    }
    let output = text.as_bytes().to_vec();
    output
}

fn rewrite_replacing_line_ending(line: &str, line_ending: &str) -> String {
    if line_ending == "\n" {
        return line.to_owned();
    }
    let trimmed = line.trim_end_matches('\r');
    format!("{}{}", trimmed, line_ending)
}

pub fn no_proc_macro_source(input: &str) -> Vec<u8> {
    let text = normalize_newlines(input);
    let mut output = Vec::new();
    let mut make_const = false;
    let mut lines: Vec<&str> = text.split('\n').collect();
    if text.ends_with('\n') {
        lines.pop();
    }
    for line in lines {
        let stripped = line.trim();
        if stripped == "use dep_const_fn::const_fn;"
            || stripped == "#[const_fn(cfg(not(feature = \"memory_encryption\")))]"
        {
            continue;
        }
        if stripped.starts_with("#[rustversion::attr(") {
            make_const = true;
            continue;
        }
        if make_const {
            let line = line
                .replace(" fn ", " const fn ")
                .replace("unsafe const fn", "const unsafe fn");
            output.extend_from_slice(line.as_bytes());
            output.push(b'\n');
            make_const = false;
            continue;
        }
        output.extend_from_slice(line.as_bytes());
        output.push(b'\n');
    }
    output
}

pub fn image_assets(text: &str) -> Vec<String> {
    let mut assets = Vec::new();
    for pattern in ["include_bytes!(", "include_str!("] {
        let mut cursor = 0;
        while let Some(pattern_start) = text[cursor..].find(pattern) {
            let start = cursor + pattern_start + pattern.len();
            if let Some(mut quote_start) = text[start..].find('"') {
                quote_start += start;
                if let Some(quote_end) = text[quote_start + 1..].find('"') {
                    assets.push(text[quote_start + 1..quote_start + 1 + quote_end].to_owned());
                }
            }
            cursor = start;
        }
    }
    assets
}
