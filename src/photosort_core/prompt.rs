use std::io::{self, Write};

/// Print `question` and read one line. Return `None` at end of input, so that a closed
/// stdin is never mistaken for pressing Enter.
pub(crate) fn ask(question: &str) -> io::Result<Option<String>> {
    print!("{}", question);
    io::stdout().flush()?;
    let mut input = String::new();
    if io::stdin().read_line(&mut input)? == 0 {
        println!();
        return Ok(None);
    }
    Ok(Some(input.trim().to_string()))
}

/// Ask a yes/no question. Enter selects `default`, and end of input always means no.
pub(crate) fn confirm(question: &str, default: bool) -> io::Result<bool> {
    let hint = if default { "[Y/n]" } else { "[y/N]" };
    Ok(match ask(&format!("{} {}: ", question, hint))? {
        None => false,
        Some(answer) if answer.is_empty() => default,
        Some(answer) => answer.eq_ignore_ascii_case("y") || answer.eq_ignore_ascii_case("yes"),
    })
}
