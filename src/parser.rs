use crate::ast::Expr;
use std::fmt;

#[derive(Debug, Clone, PartialEq)]
pub struct ParseError {
    pub line: usize,
    pub col: usize,
    pub message: String,
}

impl fmt::Display for ParseError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "parse error at {}:{}: {}", self.line, self.col, self.message)
    }
}

impl std::error::Error for ParseError {}

struct Parser<'a> {
    input: &'a str,
    pos: usize,
    line: usize,
    col: usize,
}

impl<'a> Parser<'a> {
    fn new(input: &'a str) -> Self {
        Self {
            input,
            pos: 0,
            line: 1,
            col: 1,
        }
    }

    fn peek(&self) -> Option<char> {
        self.input[self.pos..].chars().next()
    }

    fn bump(&mut self) -> Option<char> {
        let ch = self.peek()?;
        self.pos += ch.len_utf8();
        if ch == '\n' {
            self.line += 1;
            self.col = 1;
        } else {
            self.col += 1;
        }
        Some(ch)
    }

    fn err(&self, message: impl Into<String>) -> ParseError {
        ParseError {
            line: self.line,
            col: self.col,
            message: message.into(),
        }
    }

    fn skip_ws_and_comments(&mut self) {
        loop {
            match self.peek() {
                Some(c) if c.is_whitespace() => {
                    self.bump();
                }
                Some('@') => {
                    while let Some(c) = self.bump() {
                        if c == '\n' {
                            break;
                        }
                    }
                }
                _ => break,
            }
        }
    }

    fn parse_all(&mut self) -> Result<Vec<Expr>, ParseError> {
        let mut exprs = Vec::new();
        loop {
            self.skip_ws_and_comments();
            if self.peek().is_none() {
                break;
            }
            exprs.push(self.parse_expr()?);
        }
        Ok(exprs)
    }

    fn parse_expr(&mut self) -> Result<Expr, ParseError> {
        self.skip_ws_and_comments();
        match self.peek() {
            Some('(') => self.parse_list(),
            Some(')') => Err(self.err("unexpected ')'")),
            Some('[') => self.parse_string(),
            Some(']') => Err(self.err("unexpected ']'")),
            Some(_) => self.parse_token(),
            None => Err(self.err("unexpected end of input")),
        }
    }

    fn parse_list(&mut self) -> Result<Expr, ParseError> {
        let start_line = self.line;
        let start_col = self.col;
        self.bump(); // consume '('
        let mut items = Vec::new();
        loop {
            self.skip_ws_and_comments();
            match self.peek() {
                Some(')') => {
                    self.bump();
                    return Ok(Expr::List(items));
                }
                None => {
                    return Err(ParseError {
                        line: start_line,
                        col: start_col,
                        message: "unclosed '('".to_string(),
                    });
                }
                Some(_) => {
                    items.push(self.parse_expr()?);
                }
            }
        }
    }

    /// Parse a balanced `[...]` string literal. Nested `[` and `]` pairs are preserved
    /// verbatim without escaping (e.g., `[arr[0]]`). Unbalanced brackets use `\[` / `\]`.
    fn parse_string(&mut self) -> Result<Expr, ParseError> {
        let start_line = self.line;
        let start_col = self.col;
        self.bump(); // consume opening '['
        let mut depth: usize = 1;
        let mut out = String::new();
        while let Some(ch) = self.bump() {
            match ch {
                '[' => {
                    depth += 1;
                    out.push('[');
                }
                ']' => {
                    depth -= 1;
                    if depth == 0 {
                        return Ok(Expr::Str(out));
                    }
                    out.push(']');
                }
                '\\' => match self.bump() {
                    Some('[') => out.push('['),
                    Some(']') => out.push(']'),
                    Some('\\') => out.push('\\'),
                    Some('n') => out.push('\n'),
                    Some('t') => out.push('\t'),
                    Some('r') => out.push('\r'),
                    Some(other) => {
                        return Err(self.err(format!("unknown escape sequence '\\{other}'")));
                    }
                    None => {
                        return Err(ParseError {
                            line: start_line,
                            col: start_col,
                            message: "unterminated escape in string".to_string(),
                        });
                    }
                },
                other => out.push(other),
            }
        }
        Err(ParseError {
            line: start_line,
            col: start_col,
            message: "unterminated '[' string literal".to_string(),
        })
    }

    fn parse_token(&mut self) -> Result<Expr, ParseError> {
        let mut raw = String::new();
        while let Some(ch) = self.peek() {
            if ch.is_whitespace() || matches!(ch, '(' | ')' | '[' | ']' | '@') {
                break;
            }
            raw.push(ch);
            self.bump();
        }
        if raw.is_empty() {
            return Err(self.err("expected token"));
        }
        if let Some(rest) = raw.strip_prefix(":-") {
            if rest.is_empty() {
                return Err(self.err("empty key name after ':-'"));
            }
            Ok(Expr::Key(rest.to_string()))
        } else if let Some(rest) = raw.strip_prefix(':') {
            if rest.is_empty() {
                return Err(self.err("empty symbol name after ':'"));
            }
            Ok(Expr::Sym(rest.to_string()))
        } else {
            Ok(Expr::Atom(raw))
        }
    }
}

pub fn parse_document(input: &str) -> Result<Vec<Expr>, ParseError> {
    Parser::new(input).parse_all()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_basic_forms_and_comments() {
        let src = r#"
        @ comment
        (content
          (metadata :-title [Hi "world"; still fine] :-created-at (= 2026-12-27))
          (heading (+ 1) (text [Title]))
          (color (# 345456) (italic [cool])))
        "#;
        let exprs = parse_document(src).unwrap();
        assert_eq!(exprs.len(), 1);
        match &exprs[0] {
            Expr::List(items) => {
                assert_eq!(items[0], Expr::Atom("content".into()));
                assert_eq!(items.len(), 4);
            }
            _ => panic!("expected list"),
        }
    }

    #[test]
    fn parses_balanced_nested_brackets_in_strings() {
        let exprs = parse_document("(literal-block [let x = arr[0]; let y = vec![1, 2];])").unwrap();
        match &exprs[0] {
            Expr::List(items) => {
                assert_eq!(
                    items[1],
                    Expr::Str("let x = arr[0]; let y = vec![1, 2];".into())
                );
            }
            _ => panic!("expected list"),
        }
    }

    #[test]
    fn distinguishes_key_sym_and_atom() {
        let exprs = parse_document("(ref :-uri [https://x] :-inline :true :newline foo)").unwrap();
        match &exprs[0] {
            Expr::List(items) => {
                assert_eq!(items[0], Expr::Atom("ref".into()));
                assert_eq!(items[1], Expr::Key("uri".into()));
                assert_eq!(items[2], Expr::Str("https://x".into()));
                assert_eq!(items[3], Expr::Key("inline".into()));
                assert_eq!(items[4], Expr::Sym("true".into()));
                assert_eq!(items[5], Expr::Sym("newline".into()));
                assert_eq!(items[6], Expr::Atom("foo".into()));
            }
            _ => panic!("expected list"),
        }
    }
}
