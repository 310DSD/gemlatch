//! Dependency-free, best-effort TypeScript/TSX outlines.
//!
//! Entries use the Rust outline's `L{line} signature` convention and 500-character
//! limit. Declaration lines point at `interface`/`type`/`enum`/`class`/`function`
//! or `const`, not a preceding decorator/export. Method lines point at the name.
//! Bodies are omitted; type aliases retain their RHS. Inline memo/forwardRef
//! callbacks end in `…` with their wrapper parentheses closed.
//!
//! This is a lexical outline, not a TS compiler. Only file-level declarations
//! and direct class methods (including callable fields) are visited; namespaces,
//! interface members, destructured bindings and arbitrary HOC/import aliases are
//! intentionally not expanded. Regex-vs-division and JSX-vs-angle syntax use
//! expression-context heuristics. Exotic ambiguous syntax, escaped identifiers,
//! and invalid/unbalanced input may be omitted rather than guessed. Unterminated
//! literals/groups fail closed. Nesting in templates/JSX is bounded at 64.

/// Extract concise top-level TS/TSX declarations in source order.
#[must_use]
pub fn outline(source: &str) -> Vec<String> {
    let mut scanner = Scanner { source, pos: 0 };
    let mut state = LexState::default();
    let mut tokens = Vec::new();
    while let Some(token) = scanner.next(&mut state, 0) {
        tokens.push(token);
    }
    let parser = Parser::new(source, tokens);
    let mut output = Vec::new();
    let mut i = 0;
    while i < parser.tokens.len() {
        let next = parser.declaration(i, &mut output);
        // Always make progress, including on incomplete editor buffers.
        i = next
            .unwrap_or_else(|| parser.statement_end(i, parser.tokens.len()))
            .max(i + 1);
    }
    output
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Kind {
    Word,
    Literal,
    Punct,
}

#[derive(Clone, Copy)]
struct Token {
    start: usize,
    end: usize,
    line: usize,
    kind: Kind,
}

struct Scanner<'a> {
    source: &'a str,
    pos: usize,
}

struct LexState {
    expression: bool,
    previous: Option<(usize, usize)>,
    // Delimiter and whether closing it permits a regex/JSX expression.
    groups: Vec<(u8, bool)>,
}

impl Default for LexState {
    fn default() -> Self {
        Self {
            expression: true,
            previous: None,
            groups: Vec::new(),
        }
    }
}

fn ident_start(c: char) -> bool {
    c == '_' || c == '$' || c.is_alphabetic()
}

fn ident_continue(c: char) -> bool {
    ident_start(c) || c.is_numeric() || matches!(c, '\u{200c}' | '\u{200d}')
}

fn newline(c: char) -> bool {
    matches!(c, '\n' | '\r' | '\u{2028}' | '\u{2029}')
}

fn quoted_end(source: &str, start: usize) -> usize {
    let quote = source.as_bytes()[start];
    let mut i = start + 1;
    while i < source.len() {
        match source.as_bytes()[i] {
            b'\\' => {
                i += 1;
                if i < source.len() {
                    i += source[i..].chars().next().unwrap().len_utf8();
                }
            }
            c if c == quote => return i + 1,
            _ => i += source[i..].chars().next().unwrap().len_utf8(),
        }
    }
    source.len()
}

fn regex_end(source: &str, start: usize) -> Option<usize> {
    let mut i = start + 1;
    let mut class = false;
    while i < source.len() {
        let c = source[i..].chars().next()?;
        if newline(c) {
            return None;
        }
        match c {
            '\\' => {
                i += 1;
                let escaped = source[i..].chars().next()?;
                if newline(escaped) {
                    return None;
                }
                i += escaped.len_utf8();
                continue;
            }
            '[' => class = true,
            ']' => class = false,
            '/' if !class => {
                i += 1;
                while let Some(c) = source[i..].chars().next().filter(|c| ident_continue(*c)) {
                    i += c.len_utf8();
                }
                return Some(i);
            }
            _ => {}
        }
        i += c.len_utf8();
    }
    None
}

impl<'a> Scanner<'a> {
    fn trivia(&mut self) {
        loop {
            let rest = &self.source[self.pos..];
            if let Some(c) = rest.chars().next().filter(|c| c.is_whitespace()) {
                self.pos += c.len_utf8();
            } else if rest.starts_with("//") || (self.pos == 0 && rest.starts_with("#!")) {
                self.pos += rest.find(newline).unwrap_or(rest.len());
            } else if let Some(comment) = rest.strip_prefix("/*") {
                self.pos += comment.find("*/").map_or(rest.len(), |n| n + 4);
            } else {
                break;
            }
        }
    }

    fn next(&mut self, state: &mut LexState, depth: usize) -> Option<Token> {
        self.trivia();
        let start = self.pos;
        let rest = &self.source[start..];
        let c = rest.chars().next()?;
        let opaque_end = match (c, state.expression) {
            ('/', true) => regex_end(self.source, start),
            ('<', true) => jsx_end(self.source, start, depth),
            _ => None,
        };
        let kind;
        if ident_start(c) {
            kind = Kind::Word;
            self.pos += c.len_utf8();
            while let Some(c) = self.source[self.pos..]
                .chars()
                .next()
                .filter(|c| ident_continue(*c))
            {
                self.pos += c.len_utf8();
            }
        } else if c.is_ascii_digit() {
            kind = Kind::Literal;
            self.pos += 1;
            while let Some(c) = self.source[self.pos..]
                .chars()
                .next()
                .filter(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '.'))
            {
                self.pos += c.len_utf8();
            }
        } else if matches!(c, '\'' | '"') {
            kind = Kind::Literal;
            self.pos = quoted_end(self.source, start);
        } else if c == '`' {
            kind = Kind::Literal;
            self.pos = self.template_end(depth);
        } else if let Some(end) = opaque_end {
            kind = Kind::Literal;
            self.pos = end;
        } else {
            kind = Kind::Punct;
            // Keep angle brackets separate, including >> in nested type arguments.
            let width = [
                "...", "===", "!==", "**=", "&&=", "||=", "??=", "=>", "?.", "==", "!=", "++",
                "--", "&&", "||", "??", "**", "+=", "-=", "*=", "/=", "%=", "&=", "|=", "^=",
            ]
            .iter()
            .find(|op| rest.starts_with(**op))
            .map_or(c.len_utf8(), |op| op.len());
            self.pos += width;
        }
        let token = Token {
            start,
            end: self.pos,
            // Filled in one linear pass by Parser::new, not by rescanning prefixes.
            line: 0,
            kind,
        };
        state.accept(self.source, token);
        Some(token)
    }

    fn template_end(&mut self, depth: usize) -> usize {
        if depth >= 64 {
            return self.source.len();
        }
        self.pos += 1;
        while self.pos < self.source.len() {
            let rest = &self.source[self.pos..];
            if rest.starts_with('\\') {
                self.pos += 1;
                if let Some(c) = self.source[self.pos..].chars().next() {
                    self.pos += c.len_utf8();
                }
            } else if rest.starts_with('`') {
                return self.pos + 1;
            } else if rest.starts_with("${") {
                self.pos = braced_end(self.source, self.pos + 1, depth + 1);
            } else {
                self.pos += rest.chars().next().unwrap().len_utf8();
            }
        }
        self.pos
    }
}

impl LexState {
    fn accept(&mut self, source: &str, token: Token) {
        let text = &source[token.start..token.end];
        let prev = self.previous.map(|(s, e)| &source[s..e]).unwrap_or("");
        if token.kind == Kind::Literal {
            self.expression = false;
        } else if token.kind == Kind::Word {
            self.expression = matches!(
                text,
                "return"
                    | "throw"
                    | "case"
                    | "yield"
                    | "await"
                    | "typeof"
                    | "void"
                    | "delete"
                    | "new"
                    | "in"
                    | "of"
                    | "instanceof"
                    | "else"
                    | "do"
            );
        } else {
            match text {
                "(" => {
                    self.groups.push((
                        b'(',
                        matches!(prev, "if" | "for" | "while" | "with" | "switch" | "catch"),
                    ));
                    self.expression = true;
                }
                "[" => {
                    self.groups.push((b'[', false));
                    self.expression = true;
                }
                "{" => {
                    let block = !self.expression
                        || matches!(
                            prev,
                            "=>" | ")" | ";" | "{" | "else" | "try" | "finally" | "do"
                        );
                    self.groups.push((b'{', block));
                    self.expression = true;
                }
                ")" | "]" | "}" => {
                    let wanted = match text {
                        ")" => b'(',
                        "]" => b'[',
                        _ => b'{',
                    };
                    self.expression = self
                        .groups
                        .pop()
                        .filter(|(open, _)| *open == wanted)
                        .is_some_and(|(_, expression)| expression);
                }
                "." | "?." | "++" | "--" => self.expression = false,
                _ => self.expression = true,
            }
        }
        self.previous = Some((token.start, token.end));
    }
}

/// Start at `{`, skipping all nested code including nested templates and JSX.
fn braced_end(source: &str, start: usize, depth: usize) -> usize {
    if depth >= 64 {
        return source.len();
    }
    let mut scanner = Scanner {
        source,
        pos: start + 1,
    };
    let mut state = LexState::default();
    let mut braces = 1;
    while let Some(token) = scanner.next(&mut state, depth) {
        if token.kind == Kind::Punct {
            match &source[token.start..token.end] {
                "{" => braces += 1,
                "}" => {
                    braces -= 1;
                    if braces == 0 {
                        return token.end;
                    }
                }
                _ => {}
            }
        }
    }
    source.len()
}

fn jsx_name_end(source: &str, mut i: usize) -> usize {
    while let Some(c) = source[i..]
        .chars()
        .next()
        .filter(|c| ident_continue(*c) || matches!(c, '-' | '.' | ':'))
    {
        i += c.len_utf8();
    }
    i
}

/// Accept only a complete JSX element/fragment, not a generic parameter list.
fn jsx_end(source: &str, start: usize, depth: usize) -> Option<usize> {
    if depth >= 64 {
        return Some(source.len());
    }
    let mut i = start + 1;
    let name_start = i;
    let name_end = jsx_name_end(source, i);
    let fragment = source[i..].starts_with('>');
    if name_end == i && !fragment {
        return None;
    }
    let name = &source[name_start..name_end];
    i = name_end;
    if !fragment {
        loop {
            let rest = &source[i..];
            let c = rest.chars().next()?;
            if rest.starts_with("/>") {
                return Some(i + 2);
            }
            match c {
                '>' => break,
                '\'' | '"' => i = quoted_end(source, i),
                '{' => i = braced_end(source, i, depth + 1),
                // These cannot occur unquoted in a JSX opening tag. In
                // particular `<T,>` must remain a generic arrow's type list.
                '<' | ',' | ';' | '(' | ')' | '`' => return None,
                _ => i += c.len_utf8(),
            }
        }
    }
    i += 1; // >
    while i < source.len() {
        let rest = &source[i..];
        if rest.starts_with("</") {
            let end = jsx_name_end(source, i + 2);
            if &source[i + 2..end] != name {
                return None;
            }
            let mut close = end;
            while let Some(c) = source[close..].chars().next().filter(|c| c.is_whitespace()) {
                close += c.len_utf8();
            }
            return source[close..].starts_with('>').then_some(close + 1);
        } else if rest.starts_with('<') {
            i = jsx_end(source, i, depth + 1)?;
        } else if rest.starts_with('{') {
            i = braced_end(source, i, depth + 1);
        } else {
            i += rest.chars().next()?.len_utf8();
        }
    }
    None
}

struct Parser<'a> {
    source: &'a str,
    tokens: Vec<Token>,
    mates: Vec<usize>,
}

#[derive(Clone, Copy)]
enum TypeEnd {
    Body,
    Arrow,
}

struct Callable {
    end: usize,
    closings: usize,
    elided: bool,
}

impl<'a> Parser<'a> {
    fn new(source: &'a str, mut tokens: Vec<Token>) -> Self {
        let mut line = 1;
        let mut at = 0;
        for token in &mut tokens {
            for (offset, c) in source[at..token.start].char_indices() {
                if c == '\n'
                    || matches!(c, '\u{2028}' | '\u{2029}')
                    || (c == '\r' && source.as_bytes().get(at + offset + 1) != Some(&b'\n'))
                {
                    line += 1;
                }
            }
            token.line = line;
            // Include literal contents in line counting before the next token.
            at = token.start;
        }
        let mut mates = vec![tokens.len(); tokens.len()];
        let mut stack = Vec::new();
        for (i, token) in tokens.iter().enumerate() {
            if token.kind != Kind::Punct {
                continue;
            }
            let text = &source[token.start..token.end];
            match text {
                "(" | "[" | "{" => stack.push(i),
                ")" | "]" | "}" => {
                    if let Some(&open) = stack.last() {
                        let left = &source[tokens[open].start..tokens[open].end];
                        if matches!((left, text), ("(", ")") | ("[", "]") | ("{", "}")) {
                            stack.pop();
                            mates[open] = i;
                            mates[i] = open;
                        }
                    }
                }
                _ => {}
            }
        }
        Self {
            source,
            tokens,
            mates,
        }
    }

    fn text(&self, i: usize) -> &'a str {
        self.tokens
            .get(i)
            .map_or("", |t| &self.source[t.start..t.end])
    }

    fn word(&self, i: usize) -> bool {
        self.tokens.get(i).is_some_and(|t| t.kind == Kind::Word)
    }

    fn after_group(&self, i: usize, limit: usize) -> usize {
        self.mates
            .get(i)
            .copied()
            .unwrap_or(limit)
            .saturating_add(1)
            .min(limit)
    }

    fn later_line(&self, i: usize) -> bool {
        i > 0 && i < self.tokens.len() && self.tokens[i].line > self.tokens[i - 1].line
    }

    fn can_end(&self, i: usize) -> bool {
        self.tokens.get(i).is_some_and(|t| {
            t.kind == Kind::Literal
                || (t.kind == Kind::Word
                    && !matches!(
                        self.text(i),
                        "return"
                            | "throw"
                            | "new"
                            | "yield"
                            | "await"
                            | "typeof"
                            | "void"
                            | "delete"
                            | "in"
                            | "of"
                            | "instanceof"
                            | "extends"
                            | "as"
                            | "satisfies"
                            | "keyof"
                            | "readonly"
                            | "infer"
                            | "abstract"
                            | "unique"
                            | "asserts"
                            | "is"
                            | "const"
                            | "let"
                            | "var"
                            | "type"
                            | "export"
                            | "default"
                            | "declare"
                            | "interface"
                            | "enum"
                            | "class"
                            | "function"
                    ))
                || matches!(self.text(i), ")" | "]" | "}" | ">" | "++" | "--" | "!")
        })
    }

    fn new_statement(&self, i: usize) -> bool {
        if !self.later_line(i) || !self.can_end(i - 1) {
            return false;
        }
        if self.declaration_start(i) {
            return true;
        }
        // ASI must not append the next ordinary expression to a type alias.
        // Conversely, calls, indexing, type continuations and binary operators
        // can continue on the next line. Tagged templates can do so as well.
        if self.tokens[i].kind == Kind::Literal {
            return !self.text(i).starts_with('`');
        }
        !matches!(
            self.text(i),
            "." | "?."
                | "("
                | "["
                | "{"
                | "<"
                | ">"
                | "+"
                | "-"
                | "*"
                | "/"
                | "%"
                | "**"
                | "&"
                | "|"
                | "^"
                | "&&"
                | "||"
                | "??"
                | "?"
                | ":"
                | "="
                | "=="
                | "!="
                | "==="
                | "!=="
                | "=>"
                | ","
                | ";"
                | "+="
                | "-="
                | "*="
                | "/="
                | "%="
                | "&="
                | "|="
                | "^="
                | "**="
                | "&&="
                | "||="
                | "??="
                | "as"
                | "satisfies"
                | "instanceof"
                | "in"
                | "of"
                | "extends"
                | "is"
                | "else"
                | "catch"
                | "finally"
        )
    }

    fn declaration_start(&self, mut i: usize) -> bool {
        while matches!(
            self.text(i),
            "export" | "default" | "declare" | "abstract" | "async"
        ) {
            i += 1;
        }
        match self.text(i) {
            "interface" | "type" | "enum" | "class" => self.word(i + 1),
            "function" => self.word(i + 1) || matches!(self.text(i + 1), "*" | "(" | "<"),
            "const" | "let" | "var" => self.word(i + 1) || matches!(self.text(i + 1), "{" | "["),
            "import" | "namespace" | "module" => true,
            "@" => true,
            _ => false,
        }
    }

    /// Balanced generic parameters/arguments; braces inside type constraints
    /// are types, never declaration bodies. `=>` is a separate token.
    fn angle_end(&self, start: usize, limit: usize) -> Option<usize> {
        if self.text(start) != "<" {
            return None;
        }
        let mut nesting = 0;
        let mut i = start;
        while i < limit {
            match self.text(i) {
                "<" => nesting += 1,
                ">" => {
                    nesting -= 1;
                    if nesting == 0 {
                        return Some(i + 1);
                    }
                }
                "(" | "[" | "{" => {
                    i = self.after_group(i, limit);
                    continue;
                }
                ";" => return None,
                _ => {}
            }
            i += 1;
        }
        None
    }

    fn decorators_end(&self, mut i: usize, limit: usize) -> usize {
        while self.text(i) == "@" && i < limit {
            i += 1;
            if self.word(i) {
                i += 1;
                while self.text(i) == "." && self.word(i + 1) {
                    i += 2;
                }
                if self.text(i) == "<" {
                    i = self.angle_end(i, limit).unwrap_or(i);
                }
                if self.text(i) == "(" {
                    i = self.after_group(i, limit);
                }
            } else if self.text(i) == "(" {
                i = self.after_group(i, limit);
            } else {
                break;
            }
        }
        i
    }

    fn declaration(&self, start: usize, out: &mut Vec<String>) -> Option<usize> {
        let limit = self.tokens.len();
        let prefix = self.decorators_end(start, limit);
        let mut i = prefix;
        let mut exported = false;
        while matches!(
            self.text(i),
            "export" | "default" | "declare" | "abstract" | "async"
        ) {
            exported |= self.text(i) == "export";
            i += 1;
        }
        if self.text(i) == "const" && self.text(i + 1) == "enum" {
            i += 1;
        }
        match self.text(i) {
            "interface" | "enum" | "class" => {
                let kind = self.text(i);
                if !self.word(i + 1) && !(kind == "class" && exported) {
                    return None;
                }
                let body = self.body_start(i + 1, limit)?;
                self.emit(i, prefix, body, "", out);
                let close = self.mates[body];
                if kind == "class" && close < limit {
                    self.class_members(body + 1, close, out);
                }
                Some(self.after_group(body, limit))
            }
            "type" if self.word(i + 1) => {
                let end = self.statement_end(prefix, limit);
                let signature_end = if self.text(end.saturating_sub(1)) == ";" {
                    end - 1
                } else {
                    end
                };
                if self.assignment(i + 2, signature_end).is_some() {
                    self.emit(i, prefix, signature_end, "", out);
                }
                Some(end)
            }
            "function" => {
                let (end, next) = self.function_header(i, limit)?;
                self.emit(i, prefix, end, "", out);
                Some(next)
            }
            "const" if exported => {
                let end = self.statement_end(prefix, limit);
                self.const_bindings(prefix, i, end, out);
                Some(end)
            }
            _ => None,
        }
    }

    fn body_start(&self, mut i: usize, limit: usize) -> Option<usize> {
        while i < limit {
            match self.text(i) {
                "{" => return Some(i),
                ";" => return None,
                "(" | "[" => i = self.after_group(i, limit),
                "<" => i = self.angle_end(i, limit)?,
                _ if self.later_line(i) && self.declaration_start(i) => return None,
                _ => i += 1,
            }
        }
        None
    }

    /// Find a body/arrow after a return type without mistaking an object type
    /// (including union, conditional and function return types) for a body.
    fn type_end(&self, mut i: usize, limit: usize, mode: TypeEnd, member: bool) -> usize {
        let mut operand = true;
        let mut generic_function = false;
        while i < limit {
            if !operand
                && self.later_line(i)
                && (self.declaration_start(i) || (member && self.member_start(i, limit)))
            {
                break;
            }
            match self.text(i) {
                ";" | "," | "=" => break,
                "{" if !operand => break,
                "{" | "[" => {
                    i = self.after_group(i, limit);
                    operand = false;
                    continue;
                }
                "(" => {
                    let end = self.after_group(i, limit);
                    // In an arrow's return annotation a top-level function type
                    // can itself have =>. Parenthesized unions are not params.
                    let function_params = generic_function
                        || end == i + 2
                        || (i + 1..end.saturating_sub(1))
                            .any(|j| matches!(self.text(j), ":" | "," | "..."));
                    if self.text(end) == "=>" && (matches!(mode, TypeEnd::Body) || function_params)
                    {
                        i = end + 1;
                        operand = true;
                    } else {
                        i = end;
                        operand = false;
                    }
                    generic_function = false;
                    continue;
                }
                "<" => {
                    let Some(end) = self.angle_end(i, limit) else {
                        break;
                    };
                    generic_function = operand;
                    i = end;
                    if !generic_function {
                        operand = false;
                    }
                    continue;
                }
                "=>" if matches!(mode, TypeEnd::Arrow) => break,
                "|" | "&" | "?" | ":" | "=>" | "extends" | "is" => operand = true,
                "keyof" | "typeof" | "readonly" | "unique" | "infer" | "new" | "abstract"
                | "asserts" => {}
                _ => operand = false,
            }
            i += 1;
        }
        i
    }

    fn parameters(&self, mut i: usize, limit: usize) -> Option<usize> {
        if self.text(i) == "*" {
            i += 1;
        }
        if self.word(i) {
            i += 1;
        }
        if self.text(i) == "<" {
            i = self.angle_end(i, limit)?;
        }
        (self.text(i) == "(").then(|| self.after_group(i, limit))
    }

    fn function_header(&self, function: usize, limit: usize) -> Option<(usize, usize)> {
        let params = self.parameters(function + 1, limit)?;
        let end = if self.text(params) == ":" {
            self.type_end(params + 1, limit, TypeEnd::Body, false)
        } else {
            params
        };
        let next = if self.text(end) == "{" {
            self.after_group(end, limit)
        } else if self.text(end) == ";" {
            end + 1
        } else {
            end
        };
        Some((end, next))
    }

    /// Skip an entire statement, not merely braces: unbraced control bodies
    /// must not turn their function/const declarations into file-level entries.
    fn statement_end(&self, start: usize, limit: usize) -> usize {
        self.statement_end_inner(start, limit, 0)
    }

    fn statement_end_inner(&self, start: usize, limit: usize, depth: usize) -> usize {
        if start >= limit || depth >= 64 {
            return limit;
        }
        let keyword = self.text(start);
        if keyword == "{" {
            return self.after_group(start, limit);
        }
        let function = start + usize::from(keyword == "async");
        if self.text(function) == "function"
            && let Some((_, end)) = self.function_header(function, limit)
        {
            return end;
        }
        if matches!(keyword, "if" | "for" | "while" | "with" | "switch") {
            let mut condition = start + 1;
            if self.text(condition) == "await" {
                condition += 1;
            }
            if self.text(condition) == "(" {
                let body = self.after_group(condition, limit);
                let mut end = self.statement_end_inner(body, limit, depth + 1);
                if keyword == "if" && self.text(end) == "else" {
                    end = self.statement_end_inner(end + 1, limit, depth + 1);
                }
                return end;
            }
        }
        if keyword == "do" {
            let end = self.statement_end_inner(start + 1, limit, depth + 1);
            if self.text(end) == "while" && self.text(end + 1) == "(" {
                let after = self.after_group(end + 1, limit);
                return after + usize::from(self.text(after) == ";");
            }
            return end;
        }
        if keyword == "try" {
            let mut end = self.statement_end_inner(start + 1, limit, depth + 1);
            if self.text(end) == "catch" {
                end += 1;
                if self.text(end) == "(" {
                    end = self.after_group(end, limit);
                }
                end = self.statement_end_inner(end, limit, depth + 1);
            }
            if self.text(end) == "finally" {
                end = self.statement_end_inner(end + 1, limit, depth + 1);
            }
            return end;
        }
        if self.word(start) && self.text(start + 1) == ":" {
            return self.statement_end_inner(start + 2, limit, depth + 1);
        }
        let mut i = start;
        while i < limit {
            if i > start && self.new_statement(i) {
                return i;
            }
            match self.text(i) {
                ";" => return i + 1,
                "(" | "[" | "{" => {
                    i = self.after_group(i, limit);
                    if i < limit && self.text(i - 1) == "}" && self.declaration_start(i) {
                        return i;
                    }
                }
                "<" => i = self.angle_end(i, limit).unwrap_or(i + 1),
                _ => i += 1,
            }
        }
        limit
    }

    fn assignment(&self, mut i: usize, limit: usize) -> Option<usize> {
        while i < limit {
            match self.text(i) {
                "=" => return Some(i),
                "(" | "[" | "{" => i = self.after_group(i, limit),
                "<" => i = self.angle_end(i, limit).unwrap_or(i + 1),
                _ => i += 1,
            }
        }
        None
    }

    fn comma_end(&self, mut i: usize, limit: usize) -> usize {
        while i < limit {
            match self.text(i) {
                "," | ";" => return i,
                "(" | "[" | "{" => i = self.after_group(i, limit),
                "<" => i = self.angle_end(i, limit).unwrap_or(i + 1),
                _ => i += 1,
            }
        }
        limit
    }

    fn const_bindings(
        &self,
        prefix: usize,
        declaration: usize,
        limit: usize,
        out: &mut Vec<String>,
    ) {
        let mut binding = declaration + 1;
        while binding < limit {
            let end = self.comma_end(binding, limit);
            if self.word(binding)
                && let Some(eq) = self.assignment(binding + 1, end)
                && let Some(callable) = self.callable(eq + 1, end, 0)
            {
                let suffix = Self::callable_suffix(&callable);
                if binding == declaration + 1 {
                    self.emit(declaration, prefix, callable.end, &suffix, out);
                } else {
                    // Preserve export/declare/const for every declarator,
                    // but omit preceding declarators and their bodies.
                    let head = self.render(prefix, declaration + 1);
                    let tail = self.render(binding, callable.end);
                    self.emit_text(binding, format!("{head} {tail}{suffix}"), out);
                }
            }
            if self.text(end) != "," {
                break;
            }
            binding = end + 1;
        }
    }

    fn callable_suffix(callable: &Callable) -> String {
        let mut suffix = if callable.elided {
            " …".to_owned()
        } else {
            String::new()
        };
        for _ in 0..callable.closings {
            suffix.push(')');
        }
        suffix
    }

    fn callable(&self, start: usize, limit: usize, depth: usize) -> Option<Callable> {
        if start >= limit || depth >= 64 {
            return None;
        }
        // Parentheses enclosing the initializer (optionally followed by a
        // type assertion) are transparent, but an invoked IIFE is not.
        if self.text(start) == "("
            && self.mates[start] < limit
            && (self.mates[start] + 1 == limit
                || matches!(self.text(self.mates[start] + 1), "as" | "satisfies"))
        {
            let mut inner = self.callable(start + 1, self.mates[start], depth + 1)?;
            inner.closings += 1;
            inner.elided = true;
            return Some(inner);
        }
        let mut i = start;
        if self.text(i) == "async" {
            i += 1;
        }
        if self.text(i) == "function" {
            let (end, _) = self.function_header(i, limit)?;
            return Some(Callable {
                end,
                closings: 0,
                elided: false,
            });
        }
        let mut arrow = i;
        if self.text(arrow) == "<" {
            arrow = self.angle_end(arrow, limit)?;
        }
        if self.text(arrow) == "(" {
            arrow = self.after_group(arrow, limit);
        } else if self.word(arrow) {
            arrow += 1;
        }
        if self.text(arrow) == ":" {
            arrow = self.type_end(arrow + 1, limit, TypeEnd::Arrow, false);
        }
        if self.text(arrow) == "=>" {
            return Some(Callable {
                end: arrow + 1,
                closings: 0,
                elided: false,
            });
        }
        // React.memo / React.forwardRef and their unqualified imports. Do not
        // classify arbitrary calls (or callbacks passed to them) as components.
        i = start;
        if !self.word(i) {
            return None;
        }
        let mut name = self.text(i);
        i += 1;
        while self.text(i) == "." && self.word(i + 1) {
            name = self.text(i + 1);
            i += 2;
        }
        if !matches!(name, "memo" | "forwardRef") {
            return None;
        }
        if self.text(i) == "<" {
            i = self.angle_end(i, limit)?;
        }
        if self.text(i) != "(" || self.mates[i] >= limit {
            return None;
        }
        let arg_end = self.comma_end(i + 1, self.mates[i]);
        if let Some(mut inner) = self.callable(i + 1, arg_end, depth + 1) {
            inner.closings += 1;
            inner.elided = true;
            Some(inner)
        } else if arg_end > i + 1 {
            // memo(ExistingComponent): retain its first argument, not a custom
            // comparator callback (which can contain arbitrary declarations).
            Some(Callable {
                end: arg_end,
                closings: 1,
                elided: false,
            })
        } else {
            None
        }
    }

    fn member_name(&self, mut i: usize, limit: usize) -> Option<(usize, usize)> {
        i = self.decorators_end(i, limit);
        // A modifier can itself be a method name: static(), get(), async(), …
        while matches!(
            self.text(i),
            "public"
                | "private"
                | "protected"
                | "static"
                | "abstract"
                | "declare"
                | "override"
                | "readonly"
                | "accessor"
                | "async"
                | "get"
                | "set"
        ) && !matches!(self.text(i + 1), "(" | "<" | "?" | "=" | ":" | ";")
        {
            i += 1;
        }
        if self.text(i) == "*" {
            i += 1;
        }
        let name = i;
        if self.text(i) == "#" {
            i += 1;
        }
        if self.word(i) || self.tokens.get(i).is_some_and(|t| t.kind == Kind::Literal) {
            i += 1;
        } else if self.text(i) == "[" {
            i = self.after_group(i, limit);
        } else {
            return None;
        }
        if matches!(self.text(i), "?" | "!") {
            i += 1;
        }
        Some((name, i))
    }

    fn member_start(&self, start: usize, limit: usize) -> bool {
        if self.text(start) == "@" {
            return true;
        }
        self.member_name(start, limit).is_some_and(|(_, end)| {
            matches!(self.text(end), "(" | "<" | ":" | "=" | ";")
                || end == limit
                || self.later_line(end)
        })
    }

    fn member_end(&self, start: usize, limit: usize) -> usize {
        let mut i = start;
        while i < limit {
            if i > start && self.later_line(i) && self.can_end(i - 1) && self.member_start(i, limit)
            {
                return i;
            }
            match self.text(i) {
                ";" => return i + 1,
                "(" | "[" | "{" => i = self.after_group(i, limit),
                "<" => i = self.angle_end(i, limit).unwrap_or(i + 1),
                _ => i += 1,
            }
        }
        limit
    }

    fn class_members(&self, mut i: usize, limit: usize, out: &mut Vec<String>) {
        while i < limit {
            if self.text(i) == ";" {
                i += 1;
                continue;
            }
            let prefix = self.decorators_end(i, limit);
            if self.text(prefix) == "static" && self.text(prefix + 1) == "{" {
                i = self.after_group(prefix + 1, limit);
                continue;
            }
            let Some((name, mut after)) = self.member_name(prefix, limit) else {
                i = self.member_end(i, limit).max(i + 1);
                continue;
            };
            if self.text(after) == "<" {
                after = self.angle_end(after, limit).unwrap_or(after);
            }
            if self.text(after) == "(" {
                let params = self.after_group(after, limit);
                let end = if self.text(params) == ":" {
                    self.type_end(params + 1, limit, TypeEnd::Body, true)
                } else {
                    params
                };
                self.emit(name, prefix, end, "", out);
                i = if self.text(end) == "{" {
                    self.after_group(end, limit)
                } else if self.text(end) == ";" {
                    end + 1
                } else {
                    end
                };
            } else {
                let end = self.member_end(after, limit);
                let expr_end = if self.text(end.saturating_sub(1)) == ";" {
                    end - 1
                } else {
                    end
                };
                if let Some(eq) = self.assignment(after, expr_end)
                    && let Some(callable) = self.callable(eq + 1, expr_end, 0)
                {
                    self.emit(
                        name,
                        prefix,
                        callable.end,
                        &Self::callable_suffix(&callable),
                        out,
                    );
                }
                i = end.max(i + 1);
            }
        }
    }

    fn render(&self, start: usize, end: usize) -> String {
        let mut result = String::new();
        let mut prev = "";
        for i in start..end.min(self.tokens.len()) {
            let text = self.text(i);
            let attached =
                i > start && (self.word(i - 1) || matches!(prev, ")" | "]" | ">" | "?."));
            let tight_left = matches!(
                text,
                "," | ";" | ")" | "]" | ">" | "." | "?." | ":" | "?" | "!"
            ) || (matches!(text, "(" | "[" | "<") && attached && prev != "async")
                || (text == "*" && prev == "function");
            let tight_right = matches!(prev, "(" | "[" | "<" | "." | "?." | "#")
                || (prev == "*" && i >= 2 && self.text(i - 2) != "function");
            if !result.is_empty() && !tight_left && !tight_right {
                result.push(' ');
            }
            // An entry must stay on one line, even with multiline defaults.
            for (n, part) in text.split_whitespace().enumerate() {
                if n > 0 {
                    result.push(' ');
                }
                result.push_str(part);
            }
            prev = text;
            if result.chars().count() > 500 {
                break;
            }
        }
        result
    }

    fn emit(&self, line_at: usize, start: usize, end: usize, suffix: &str, out: &mut Vec<String>) {
        self.emit_text(line_at, format!("{}{suffix}", self.render(start, end)), out);
    }

    fn emit_text(&self, line_at: usize, text: String, out: &mut Vec<String>) {
        let Some(token) = self.tokens.get(line_at) else {
            return;
        };
        let clipped = if text.chars().count() > 500 {
            text.chars().take(499).chain(std::iter::once('…')).collect()
        } else {
            text
        };
        out.push(format!("L{} {clipped}", token.line));
    }
}

#[cfg(test)]
mod tests {
    use super::outline;

    #[test]
    fn top_level_types_functions_and_precise_keyword_lines() {
        let source = "// 顶层声明\nexport\ninterface 属性<T extends { id: string }> extends Base<T> {\n  name: string\n}\nexport type Result<T> = { value: T; error?: string } | null\nconst enum Mode { A, B }\nexport default async function\n加载<T>(\n  id: T,\n): Promise<{ value: T }> {\n  function hidden() {}\n  return { value: id };\n}\n";
        assert_eq!(
            outline(source),
            vec![
                "L3 export interface 属性<T extends { id: string }> extends Base<T>",
                "L6 export type Result<T> = { value: T; error?: string } | null",
                "L7 const enum Mode",
                "L8 export default async function 加载<T>(id: T,): Promise<{ value: T }>",
            ]
        );
    }

    #[test]
    fn comments_strings_templates_and_regex_cannot_forge_declarations() {
        let source = r#"/*
export interface Fake {}
function nope() {}
*/
const text = "export const lie = () => {}";
const escaped = 'it\'s function nope() {}';
const template = `原文
export class Fake {}
${ /[{}]/.test("}") ? `${(() => { function hidden() {} })()}` : "" }
export function lie() {}
`;
const pattern = /[{}\/]+function fake\(\)\{\}/g;
const another = /export const nope = \(\) => \{\}/;
// function ghost() {}
export function 真正(): { ok: boolean } { return { ok: true }; }
"#;
        assert_eq!(
            outline(source),
            vec!["L15 export function 真正(): { ok: boolean }"]
        );
    }

    #[test]
    fn jsx_text_attributes_fragments_and_expression_bodies_are_opaque() {
        let source = r#"const view = <>
  <Widget title="function fake() {}" data-value={/}/.test("}")}>
    export function fake() {}
    {(() => { function notTopLevel() {} return <span>{`text ${"}"}`}</span>; })()}
    <div>class 假声明 {}</div>
  </Widget>
</>
export const View = (props: Props) => (
  <section onClick={() => { function nested() {} }}>
    interface Fake {}
    {props.items.map(item => <span key={item}>{item}</span>)}
  </section>
)
export function after() {}
"#;
        assert_eq!(
            outline(source),
            vec![
                "L8 export const View = (props: Props) =>",
                "L14 export function after()",
            ]
        );
    }

    #[test]
    fn generic_arrows_multiline_params_and_object_returns() {
        let source = r#"export const identity = <T,>(value: T): T => value
export const pick = async <T extends { id: string }, U = Map<string, T>>(
  value: T,
  fallback: U,
): Promise<{ value: T; fallback: U }> => ({ value, fallback })
export const union = (value: string): { kind: "yes" } | { kind: "no" } => ({ kind: "yes" })
export const conditional = <T,>(x: T): T extends string ? { a: T } : { b: T } => x as any
function mapped<T>(): { [K in keyof T]: T[K] } { throw new Error() }
"#;
        assert_eq!(
            outline(source),
            vec![
                "L1 export const identity = <T,>(value: T): T =>",
                "L2 export const pick = async <T extends { id: string }, U = Map<string, T>>(value: T, fallback: U,): Promise<{ value: T; fallback: U }> =>",
                "L6 export const union = (value: string): { kind: \"yes\" } | { kind: \"no\" } =>",
                "L7 export const conditional = <T,>(x: T): T extends string? { a: T }: { b: T } =>",
                "L8 function mapped<T>(): { [K in keyof T]: T[K] }",
            ]
        );
    }

    #[test]
    fn function_expressions_and_react_wrappers() {
        let source = r#"export const plain = function named<T>(value: T): { value: T } { return { value }; };
export const Async = async function(props: Props) { return <div />; }
export const Card = React.memo<Props>(
  ({ title }: Props): JSX.Element => <article>{title}</article>,
  (a, b) => { function comparatorLocal() {} return a === b; }
);
export const Input = memo(forwardRef<HTMLInputElement, Props>(function Input(props, ref) {
  class Hidden {}
  return <input ref={ref} />;
}));
export const Ref = React.forwardRef<HTMLDivElement, Props>((props, ref) => <div ref={ref} />)
export const Existing = memo(Card, () => { function hidden() {} return true; })
const Local = () => <div />
export const notCallable = run(() => { function hidden() {} });
"#;
        assert_eq!(
            outline(source),
            vec![
                "L1 export const plain = function named<T>(value: T): { value: T }",
                "L2 export const Async = async function(props: Props)",
                "L3 export const Card = React.memo<Props>(({ title }: Props): JSX.Element => …)",
                "L7 export const Input = memo(forwardRef<HTMLInputElement, Props>(function Input(props, ref) …))",
                "L11 export const Ref = React.forwardRef<HTMLDivElement, Props>((props, ref) => …)",
                "L12 export const Existing = memo(Card)",
            ]
        );
    }

    #[test]
    fn class_direct_methods_overloads_decorators_and_callable_fields() {
        let source = r#"@sealed({ callback: () => { function hidden() {} } })
export abstract class Store<T extends { id: string }> extends Base<T> {
  value: T
  constructor(private initial: T) { function hidden() {} }
  @trace("load")
  public async load<U>(
    key: U,
  ): Promise<{ value: T }> { return { value: this.value }; }
  protected abstract transform(value: T): { value: T }
  get current(): T { return this.value }
  set current(value: T) { this.value = value }
  *entries(): IterableIterator<T> { yield this.value; }
  #privateMethod(): void {}
  [Symbol.iterator](): Iterator<T> { return this.entries(); }
  static { class Hidden {} function hidden() {} }
  callback = (value: T): { ok: boolean } => ({ ok: true })
  object = { nested() { function hidden() {} } }
  get(): string { return "get"; }
  static create(value: string): Store<string>;
  static create(value: unknown): Store<any> { return new Store(value); }
}
function outside() {}
"#;
        assert_eq!(
            outline(source),
            vec![
                "L2 export abstract class Store<T extends { id: string }> extends Base<T>",
                "L4 constructor(private initial: T)",
                "L6 public async load<U>(key: U,): Promise<{ value: T }>",
                "L9 protected abstract transform(value: T): { value: T }",
                "L10 get current(): T",
                "L11 set current(value: T)",
                "L12 *entries(): IterableIterator<T>",
                "L13 #privateMethod(): void",
                "L14 [Symbol.iterator](): Iterator<T>",
                "L16 callback = (value: T): { ok: boolean } =>",
                "L18 get(): string",
                "L19 static create(value: string): Store<string>",
                "L20 static create(value: unknown): Store<any>",
                "L22 function outside()",
            ]
        );
    }

    #[test]
    fn unexported_initializers_blocks_and_control_flow_do_not_leak() {
        let source = r#"const one =
function notTopLevel() { function nested() {} }
const two =
async function alsoNotTopLevel() {}
const object = { method() { class Hidden {} } }
if (ok)
  function conditional() {}
else
  function alternative() {}
for (const item of items) { function nested() {} }
while (ok) function hiddenLoop() {}
do { function hiddenDo() {} } while (ok)
try { function hiddenTry() {} } catch (error) { class Hidden {} } finally { function hiddenFinally() {} }
label: { function hiddenLabel() {} }
namespace Internal { export function hiddenNamespace() {} }
export function visible() {}
"#;
        assert_eq!(outline(source), vec!["L16 export function visible()"]);
    }

    #[test]
    fn semicolonless_declarations_and_multiple_const_bindings() {
        let source = r#"import type { Props } from "./props"
export type Handler = (props: Props) => { ok: boolean }
export interface A { x: number } export class B { run() {} }
export const first = () => ({ a: 1 }), second = <T,>(x: T) => x, ordinary = 42
export const third: (x: string) => { size: number } = x => ({ size: x.length })
function overload(x: string): { ok: true };
function overload(x: unknown): { ok: boolean } { return { ok: true } }
"#;
        assert_eq!(
            outline(source),
            vec![
                "L2 export type Handler = (props: Props) => { ok: boolean }",
                "L3 export interface A",
                "L3 export class B",
                "L3 run()",
                "L4 export const first = () =>",
                "L4 export const second = <T,>(x: T) =>",
                "L5 export const third: (x: string) => { size: number } = x =>",
                "L6 function overload(x: string): { ok: true }",
                "L7 function overload(x: unknown): { ok: boolean }",
            ]
        );
    }

    #[test]
    fn function_return_types_and_predicates_are_not_bodies() {
        let source = r#"function factory(): (x: string) => { value: string } { return x => ({ value: x }); }
function check(x: unknown): x is { id: string } { return true; }
function assert(x: unknown): asserts x is { id: string } { }
export const factoryArrow = (): () => { value: string } => () => ({ value: "a" })
export const grouped = ((x: string) => x)
export const Parenthesized = memo(((props: Props) => <div />))
"#;
        assert_eq!(
            outline(source),
            vec![
                "L1 function factory(): (x: string) => { value: string }",
                "L2 function check(x: unknown): x is { id: string }",
                "L3 function assert(x: unknown): asserts x is { id: string }",
                "L4 export const factoryArrow = (): () => { value: string } =>",
                "L5 export const grouped = ((x: string) => …)",
                "L6 export const Parenthesized = memo(((props: Props) => …))",
            ]
        );
    }

    #[test]
    fn regex_control_context_division_and_line_endings() {
        let source = "#!/usr/bin/env node\r\nconst ratio = 10 / 2 / 5\r\nif (ok) /[{}]/.test(value);\r\nexport\r\nasync function 真正() {}\r\nexport const f = (n = /[}]/.test(\"}\")) => n\r\n";
        assert_eq!(
            outline(source),
            vec![
                "L5 export async function 真正()",
                "L6 export const f = (n = /[}]/.test(\"}\")) =>",
            ]
        );
        assert_eq!(
            outline("// 注释\rexport type 中文 = string\u{2028}function f() {}"),
            vec!["L2 export type 中文 = string", "L3 function f()",]
        );
    }

    #[test]
    fn split_exports_asi_expressions_and_asserted_components() {
        let source = r#"export
const
  identity = <T>(value: T) => value,
  second = (value: string) => value
export type Value =
  | { value: string }
  | null
console.log("not part of Value")
export const Asserted = ((props: Props) => <div>{props.title}</div>) satisfies React.FC<Props>
export const Cast = React.memo(((props: Props) => <div />) as React.FC<Props>)
export const iife = (() => { function hidden() {} return 1; })()
function after() {}
"#;
        assert_eq!(
            outline(source),
            vec![
                "L2 export const identity = <T>(value: T) =>",
                "L4 export const second = (value: string) =>",
                "L5 export type Value = | { value: string } | null",
                "L9 export const Asserted = ((props: Props) => …)",
                "L10 export const Cast = React.memo(((props: Props) => …))",
                "L12 function after()",
            ]
        );
    }

    #[test]
    fn unbraced_control_statements_after_ordinary_expressions_are_not_top_level() {
        let source = r#"console.log("before")
if (ok)
  function hidden() {}
else if (other)
  function hiddenToo() {}
else
  for (const x of xs)
    function hiddenLoop() {}
export const visible = () => 1
"#;
        assert_eq!(outline(source), vec!["L9 export const visible = () =>"]);
    }

    #[test]
    fn incomplete_input_is_bounded_and_does_not_panic() {
        for source in [
            "",
            "// 注释",
            "/* never ends",
            "const x = `never ${ {",
            "const x = 'never\nfunction hidden() {}",
            "const x = (\nfunction hidden() {}",
            "export const",
            "export class C { method(",
            "export type T =",
        ] {
            let _ = outline(source);
        }
        assert!(outline("const x = (\nfunction hidden() {}").is_empty());
        assert!(outline("/* function hidden() {}\nexport class Hidden {}").is_empty());
        let source = format!("export type Long = '{}'", "文".repeat(600));
        let result = outline(&source);
        assert_eq!(result.len(), 1);
        assert_eq!(result[0].strip_prefix("L1 ").unwrap().chars().count(), 500);
        assert!(result[0].ends_with('…'));
    }
}
