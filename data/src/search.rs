//! Parser for the hyalo boolean query grammar.
//!
//! `find` evaluates the parsed tree against the FTS5 block index. Parsing here
//! (rather than passing the string straight to `MATCH`) keeps hyalo's unusual
//! precedence — `OR` binds tighter than `AND` — and makes `-term` negation
//! possible on top of FTS5's binary `NOT`.

/// A parsed full-text query.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum SearchNode {
    /// A single word.
    Term(String),
    /// A trailing-`*` prefix.
    Prefix(String),
    /// A quoted phrase, with `~N` slop discarded.
    Phrase(String),
    /// All children must match.
    And(Vec<SearchNode>),
    /// Any child may match.
    Or(Vec<SearchNode>),
    /// The child must not match.
    Not(Box<SearchNode>),
}

impl SearchNode {
    /// Render one leaf as an FTS5 query. Parentheses, `AND`, `OR` and `NOT`
    /// are never part of a leaf: only `Term`, `Prefix` and `Phrase` reach it.
    pub(crate) fn fts_leaf(&self) -> String {
        match self {
            SearchNode::Term(term) => format!("\"{}\"", escape(term)),
            SearchNode::Prefix(prefix) => format!("\"{}\"*", escape(prefix)),
            SearchNode::Phrase(phrase) => format!("\"{}\"", escape(phrase)),
            SearchNode::And(_) | SearchNode::Or(_) | SearchNode::Not(_) => {
                unreachable!("composite nodes are not FTS leaves")
            }
        }
    }
}

fn escape(text: &str) -> String {
    text.replace('"', "\"\"")
}

/// Parse a hyalo search query.
///
/// Grammar, loosest binding first:
///
/// ```text
/// query   := and_expr
/// and_expr:= or_expr ( ["AND"] or_expr )*
/// or_expr := unary ( "OR" unary )*
/// unary   := "-" unary | primary
/// primary := WORD | PREFIX* | "PHRASE" | "(" and_expr ")"
/// ```
pub(crate) fn parse(input: &str) -> Result<SearchNode, String> {
    let tokens = lex(input)?;
    if tokens.is_empty() {
        return Err("empty search query".into());
    }
    let mut parser = Parser {
        tokens,
        position: 0,
    };
    let node = parser.parse_and()?;
    if parser.position != parser.tokens.len() {
        return Err("unexpected `)` in search query".into());
    }
    Ok(node)
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum Token {
    Open,
    Close,
    And,
    Or,
    Not,
    Term(String),
    Prefix(String),
    Phrase(String),
}

fn lex(input: &str) -> Result<Vec<Token>, String> {
    let mut tokens = Vec::new();
    let mut chars = input.chars().peekable();
    while let Some(character) = chars.next() {
        if character.is_whitespace() {
            continue;
        }
        match character {
            '(' => tokens.push(Token::Open),
            ')' => tokens.push(Token::Close),
            '-' => tokens.push(Token::Not),
            '"' => {
                let mut phrase = String::new();
                let mut closed = false;
                for next in chars.by_ref() {
                    if next == '"' {
                        closed = true;
                        break;
                    }
                    phrase.push(next);
                }
                if !closed {
                    return Err("unterminated quote in search query".into());
                }
                // Hyalo accepts `"phrase"~N` slop. FTS5 has no direct slop
                // suffix, so consume it and search the phrase itself.
                if chars.peek() == Some(&'~') {
                    chars.next();
                    while chars.peek().is_some_and(char::is_ascii_digit) {
                        chars.next();
                    }
                }
                if phrase.is_empty() {
                    continue;
                }
                tokens.push(Token::Phrase(phrase));
            }
            _ => {
                let mut word = String::from(character);
                while let Some(next) = chars.peek().copied() {
                    if next.is_whitespace() || matches!(next, '(' | ')' | '"') {
                        break;
                    }
                    chars.next();
                    word.push(next);
                }
                if word.eq_ignore_ascii_case("AND") {
                    tokens.push(Token::And);
                } else if word.eq_ignore_ascii_case("OR") {
                    tokens.push(Token::Or);
                } else if word.eq_ignore_ascii_case("NOT") {
                    tokens.push(Token::Not);
                } else if let Some(prefix) = word.strip_suffix('*')
                    && !prefix.is_empty()
                {
                    tokens.push(Token::Prefix(prefix.to_string()));
                } else if !word.is_empty() {
                    tokens.push(Token::Term(word));
                }
            }
        }
    }
    Ok(tokens)
}

struct Parser {
    tokens: Vec<Token>,
    position: usize,
}

impl Parser {
    fn peek(&self) -> Option<&Token> {
        self.tokens.get(self.position)
    }

    fn next(&mut self) -> Option<Token> {
        let token = self.tokens.get(self.position).cloned();
        self.position += usize::from(token.is_some());
        token
    }

    fn parse_and(&mut self) -> Result<SearchNode, String> {
        let mut nodes = vec![self.parse_or()?];
        loop {
            match self.peek() {
                None | Some(Token::Close) => break,
                Some(Token::And) => {
                    self.position += 1;
                }
                Some(Token::Or) => break,
                Some(_) => {}
            }
            nodes.push(self.parse_or()?);
        }
        Ok(match nodes.len() {
            1 => nodes.pop().expect("one node"),
            _ => SearchNode::And(nodes),
        })
    }

    fn parse_or(&mut self) -> Result<SearchNode, String> {
        let mut nodes = vec![self.parse_unary()?];
        while matches!(self.peek(), Some(Token::Or)) {
            self.position += 1;
            if self.peek().is_none() || matches!(self.peek(), Some(Token::Close)) {
                break;
            }
            nodes.push(self.parse_unary()?);
        }
        Ok(match nodes.len() {
            1 => nodes.pop().expect("one node"),
            _ => SearchNode::Or(nodes),
        })
    }

    fn parse_unary(&mut self) -> Result<SearchNode, String> {
        if matches!(self.peek(), Some(Token::Not)) {
            self.position += 1;
            let node = self.parse_unary()?;
            return Ok(SearchNode::Not(Box::new(node)));
        }
        self.parse_primary()
    }

    fn parse_primary(&mut self) -> Result<SearchNode, String> {
        match self.next() {
            Some(Token::Open) => {
                let node = self.parse_and()?;
                if !matches!(self.next(), Some(Token::Close)) {
                    return Err("missing `)` in search query".into());
                }
                Ok(node)
            }
            Some(Token::Term(term)) => Ok(SearchNode::Term(term)),
            Some(Token::Prefix(prefix)) => Ok(SearchNode::Prefix(prefix)),
            Some(Token::Phrase(phrase)) => Ok(SearchNode::Phrase(phrase)),
            Some(Token::Close) => Err("unexpected `)` in search query".into()),
            Some(Token::And | Token::Or | Token::Not) | None => {
                Err("expected a search term".into())
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{SearchNode, parse};

    #[test]
    fn or_binds_tighter_than_and() {
        assert_eq!(
            parse("a OR b AND c").unwrap(),
            SearchNode::And(vec![
                SearchNode::Or(vec![
                    SearchNode::Term("a".into()),
                    SearchNode::Term("b".into()),
                ]),
                SearchNode::Term("c".into()),
            ])
        );
    }

    #[test]
    fn negation_and_groups_parse() {
        assert_eq!(
            parse("(a -b) OR \"two words\"").unwrap(),
            SearchNode::Or(vec![
                SearchNode::And(vec![
                    SearchNode::Term("a".into()),
                    SearchNode::Not(Box::new(SearchNode::Term("b".into()))),
                ]),
                SearchNode::Phrase("two words".into()),
            ])
        );
    }
}
