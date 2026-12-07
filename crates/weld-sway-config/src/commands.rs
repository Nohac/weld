//! Comma-separated command spelling for window-rule interpreters.

use anyhow::{Result, anyhow};
use winnow::{
    Parser, Result as ParseResult,
    ascii::{space0, space1},
    combinator::{alt, delimited, repeat, separated, terminated},
    token::{any, take_while},
};

/// Split commands at unquoted commas, retaining each argument's original spelling.
///
/// # Errors
/// Rejects empty commands, unmatched quotes and unquoted semicolons.
pub fn parse(source: &str) -> Result<Vec<Vec<&str>>> {
    delimited(space0, separated(1.., command, (',', space0)), space0)
        .parse(source)
        .map_err(|error| anyhow!("invalid window-rule command list: {error}"))
}

fn command<'a>(input: &mut &'a str) -> ParseResult<Vec<&'a str>> {
    terminated(separated(1.., word, space1), space0).parse_next(input)
}

fn quoted<'a>(quote: char) -> impl Parser<&'a str, (), winnow::error::ContextError> {
    delimited(
        quote,
        repeat::<_, _, (), _, _>(
            0..,
            alt((
                ('\\', any).void(),
                any.verify(move |c: &char| *c != quote && *c != '\\').void(),
            )),
        ),
        quote,
    )
    .void()
}

fn word<'a>(input: &mut &'a str) -> ParseResult<&'a str> {
    repeat::<_, _, (), _, _>(
        1..,
        alt((
            ('\\', any).void(),
            quoted('"'),
            quoted('\''),
            take_while(1.., |c: char| {
                !c.is_whitespace() && !matches!(c, ',' | ';' | '"' | '\'' | '\\')
            })
            .void(),
        )),
    )
    .take()
    .parse_next(input)
}
