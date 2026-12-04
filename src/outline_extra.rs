//! Small, dependency-free declaration scanners for C, Python and Kotlin.
//! This is deliberately an outline heuristic, not a complete parser.

use regex::Regex;
use std::sync::LazyLock;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Language {
    C,
    Python,
    Kotlin,
}

/// Return 1-based declaration lines for one supported extension.
pub fn outline(source: &str, extension: &str) -> Vec<String> {
    let language = match extension {
        "c" | "h" => Language::C,
        "py" => Language::Python,
        "kt" | "kts" => Language::Kotlin,
        _ => return Vec::new(),
    };
    let masked = mask(source, language);
    match language {
        Language::C => outline_c(source, &masked),
        Language::Python => outline_python(source, &masked),
        Language::Kotlin => outline_kotlin(source, &masked),
    }
}

fn mask(source: &str, language: Language) -> String {
    let chars = source.chars().collect::<Vec<_>>();
    let mut output = chars.clone();
    let mut index = 0;
    let mut block_depth = 0usize;
    let mut quote = None;
    let mut triple = false;
    let mut escaped = false;
    let mut preprocessor = false;
    let mut line_start = true;
    while index < chars.len() {
        let current = chars[index];
        let next = chars.get(index + 1).copied();
        let third = chars.get(index + 2).copied();
        if current == '\n' {
            let prev_non_cr = if index > 0 && chars[index - 1] == '\r' {
                index.checked_sub(2).and_then(|i| chars.get(i).copied())
            } else {
                index.checked_sub(1).and_then(|i| chars.get(i).copied())
            };
            if preprocessor && prev_non_cr != Some('\\') {
                preprocessor = false;
            }
            if !triple {
                quote = None;
            }
            line_start = true;
            escaped = false;
            index += 1;
            continue;
        }
        if language == Language::C && line_start {
            if current.is_whitespace() {
                index += 1;
                continue;
            }
            if current == '#' {
                preprocessor = true;
            }
            line_start = false;
        }
        if preprocessor {
            output[index] = ' ';
            index += 1;
            continue;
        }
        if block_depth > 0 {
            output[index] = ' ';
            if current == '/' && next == Some('*') {
                if language == Language::Kotlin {
                    block_depth += 1;
                }
                output[index + 1] = ' ';
                index += 2;
            } else if current == '*' && next == Some('/') {
                block_depth -= 1;
                output[index + 1] = ' ';
                index += 2;
            } else {
                index += 1;
            }
            continue;
        }
        if let Some(delimiter) = quote {
            output[index] = ' ';
            if triple && current == delimiter && next == Some(delimiter) && third == Some(delimiter)
            {
                output[index + 1] = ' ';
                output[index + 2] = ' ';
                quote = None;
                triple = false;
                index += 3;
                continue;
            }
            if !triple && !escaped && current == delimiter {
                quote = None;
            }
            escaped = !triple && current == '\\' && !escaped;
            index += 1;
            continue;
        }
        if language == Language::Python && current == '#' {
            while index < chars.len() && chars[index] != '\n' {
                output[index] = ' ';
                index += 1;
            }
            continue;
        }
        if current == '/' && next == Some('/') && language != Language::Python {
            while index < chars.len() && chars[index] != '\n' {
                output[index] = ' ';
                index += 1;
            }
            continue;
        }
        if current == '/' && next == Some('*') && language != Language::Python {
            block_depth = 1;
            output[index] = ' ';
            output[index + 1] = ' ';
            index += 2;
            continue;
        }
        if current == '"' && language == Language::Kotlin && next == Some('"') && third == Some('"')
        {
            quote = Some('"');
            triple = true;
            output[index] = ' ';
            output[index + 1] = ' ';
            output[index + 2] = ' ';
            index += 3;
            continue;
        }
        if language == Language::Python
            && current == '\''
            && next == Some('\'')
            && third == Some('\'')
        {
            quote = Some('\'');
            triple = true;
            output[index] = ' ';
            output[index + 1] = ' ';
            output[index + 2] = ' ';
            index += 3;
            continue;
        }
        if language == Language::Python && current == '"' && next == Some('"') && third == Some('"')
        {
            quote = Some('"');
            triple = true;
            output[index] = ' ';
            output[index + 1] = ' ';
            output[index + 2] = ' ';
            index += 3;
            continue;
        }
        if current == '"' || current == '\'' {
            quote = Some(current);
            output[index] = ' ';
            index += 1;
            continue;
        }
        index += 1;
    }
    output.into_iter().collect()
}

fn outline_c(original: &str, masked: &str) -> Vec<String> {
    static DECL: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r"(?s)^\s*(?:typedef\b|(?:struct|enum|union)\s+[A-Za-z_]\w*\b|[A-Za-z_][\w\s\*]*\s+[A-Za-z_]\w*\s*\([^;{}]*\)\s*(?:\{|;))")
            .expect("static C declaration regex")
    });
    let original_lines = original.lines().collect::<Vec<_>>();
    let masked_lines = masked.lines().collect::<Vec<_>>();
    let mut output = Vec::new();
    let mut depth = 0i32;
    let mut declaration = String::new();
    let mut start = 0usize;
    let mut in_top_declaration = false;
    for (index, line) in masked_lines.iter().enumerate() {
        let trimmed = line.trim();
        if depth == 0 && !in_top_declaration && !trimmed.is_empty() {
            declaration.clear();
            start = index;
            in_top_declaration = true;
        }
        if in_top_declaration {
            declaration.push_str(trimmed);
            declaration.push(' ');
            if (trimmed.contains(';') || trimmed.contains('{')) && DECL.is_match(&declaration) {
                let original_header = original_lines.get(start..=index).unwrap_or(&[]).join(" ");
                let header = original_header
                    .split(['{', ';'])
                    .next()
                    .unwrap_or(&original_header)
                    .trim();
                output.push(format!("L{} {}", start + 1, clip(header, 360)));
                in_top_declaration = false;
            } else if trimmed.contains(';')
                || (trimmed.contains('{') && !DECL.is_match(&declaration))
            {
                in_top_declaration = false;
            }
        }
        depth += line.chars().filter(|ch| *ch == '{').count() as i32;
        depth -= line.chars().filter(|ch| *ch == '}').count() as i32;
        depth = depth.max(0);
    }
    output
}

fn outline_python(original: &str, masked: &str) -> Vec<String> {
    static DECL: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r"^(?:async\s+def|def|class)\s+[A-Za-z_]\w*")
            .expect("static Python declaration regex")
    });
    let mut output = Vec::new();
    let mut class_indent: Option<usize> = None;
    let mut fn_indent: Option<usize> = None;
    for (index, (original_line, masked_line)) in original.lines().zip(masked.lines()).enumerate() {
        if masked_line.trim().is_empty() {
            continue;
        }
        let indent = masked_line
            .chars()
            .take_while(|ch| *ch == ' ' || *ch == '\t')
            .map(|ch| if ch == '\t' { 4 } else { 1 })
            .sum::<usize>();
        if fn_indent.is_some_and(|func| indent <= func) {
            fn_indent = None;
        }
        if class_indent.is_some_and(|class| indent <= class) {
            class_indent = None;
        }
        let content = masked_line.trim();
        if DECL.is_match(content)
            && fn_indent.is_none()
            && (indent == 0 || class_indent.is_some_and(|class| indent > class))
        {
            let header = original_line.trim();
            output.push(format!(
                "L{} {}",
                index + 1,
                clip(header.trim_end_matches(':'), 360)
            ));
            if content.starts_with("class ") {
                class_indent = Some(indent);
            } else {
                fn_indent = Some(indent);
            }
        }
    }
    output
}

fn outline_kotlin(original: &str, masked: &str) -> Vec<String> {
    static DECL: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r"\b(class|interface|object|fun|typealias)\s+[A-Za-z_][\w<>?.]*")
            .expect("static Kotlin declaration regex")
    });
    let originals = original.lines().collect::<Vec<_>>();
    let mut output = Vec::new();
    let mut depth = 0i32;
    for (index, line) in masked.lines().enumerate() {
        if depth <= 1
            && let Some(found) = DECL.find(line)
        {
            let original_line = originals.get(index).copied().unwrap_or(line);
            let column = line[..found.start()].chars().count();
            let prefix = original_line
                .char_indices()
                .nth(column)
                .map_or(original_line.len(), |(offset, _)| offset);
            let header = original_line[prefix..]
                .split(['{', '='])
                .next()
                .unwrap_or(&original_line[prefix..])
                .trim()
                .trim_end_matches(';');
            output.push(format!("L{} {}", index + 1, clip(header, 360)));
        }
        depth += line.chars().filter(|ch| *ch == '{').count() as i32;
        depth -= line.chars().filter(|ch| *ch == '}').count() as i32;
        depth = depth.max(0);
    }
    output
}

fn clip(text: &str, max_chars: usize) -> String {
    if text.chars().count() <= max_chars {
        text.to_owned()
    } else {
        text.chars()
            .take(max_chars.saturating_sub(1))
            .chain(std::iter::once('…'))
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn python_and_kotlin_comments_and_strings_do_not_forge_declarations() {
        let python = "class Cat:\n    def speak(self):\n        def inner_helper():\n            pass\n        text = '''\\nclass Fake:\n    def fake():\\n'''\n# def nope():\ndef outside():\n    pass\n";
        let py = outline(python, "py");
        assert!(py.iter().any(|line| line.contains("class Cat")));
        assert!(py.iter().any(|line| line.contains("def speak")));
        assert!(py.iter().any(|line| line.contains("def outside")));
        assert!(!py.iter().any(|line| {
            line.contains("Fake") || line.contains("nope") || line.contains("inner_helper")
        }));

        let kotlin = "/* outer /* nested */ done */\nclass Cat {\n  val brace = '{'\n  fun speak() {}\n  val text = \"\"\"\n  class Fake\n  \"\"\"\n}\n";
        let kt = outline(kotlin, "kt");
        assert_eq!(kt.len(), 2, "{kt:?}");
        assert!(kt.iter().any(|line| line.contains("class Cat")));
        assert!(kt.iter().any(|line| line.contains("fun speak")));
    }

    #[test]
    fn c_scanner_skips_comments_strings_and_preprocessor_continuations() {
        let source = "#define FAKE \\\r\nint fake_crlf(void);\r\n/* int nope(void); */\r\nstruct Thing { int value; };\r\nint run(int x) { return x; }\r\nconst char *s = \"int ghost(void);\";\r\n";
        let result = outline(source, "c");
        assert!(
            result.iter().any(|line| line.contains("struct Thing")),
            "{result:?}"
        );
        assert!(
            result.iter().any(|line| line.contains("run(int x)")),
            "{result:?}"
        );
        assert!(!result.iter().any(|line| {
            line.contains("FAKE")
                || line.contains("fake_crlf")
                || line.contains("nope")
                || line.contains("ghost")
        }));
    }
}
