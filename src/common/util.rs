use tracing::{error, trace};

/// Split a startup command into arguments. A quote left open at the end of the
/// line keeps the rest of the text in the same argument.
pub fn parse_command(command: &str) -> Vec<String> {
    let mut parts = Vec::new();
    let mut current_part = None;
    // `Some(q)` = inside a `q`-delimited quote group; only the matching `q`
    // closes it. A different quote char inside the group is a literal, so a
    // double-quoted phrase keeps inner spaces and apostrophes intact.
    let mut quote_char: Option<char> = None;
    let mut chars = command.chars();

    while let Some(ch) = chars.next() {
        let part = match ch {
            '\'' | '"' if quote_char.is_none() || quote_char == Some(ch) => {
                if quote_char.take().is_some() {
                    current_part.get_or_insert_with(String::new);
                } else {
                    quote_char = Some(ch);
                }
                continue;
            }
            ' ' | '\t' if quote_char.is_none() => {
                if let Some(part) = current_part.take() {
                    parts.push(part);
                }
                continue;
            }
            _ => current_part.get_or_insert_with(String::new),
        };
        let ch = if ch == '\\' && quote_char.is_some() {
            match chars.next() {
                Some('n') => '\n',
                Some('t') => '\t',
                Some('r') => '\r',
                Some(escaped @ ('\\' | '\'' | '"')) => escaped,
                Some(literal) => {
                    part.push('\\');
                    literal
                }
                None => '\\',
            }
        } else {
            ch
        };
        part.push(ch);
    }

    parts.extend(current_part);
    parts
}

pub fn execute_startup_commands(commands: &[String]) {
    if commands.is_empty() {
        return;
    }

    trace!("Executing {} startup commands", commands.len());

    for (i, command) in commands.iter().enumerate() {
        trace!("Executing startup command {}: {}", i + 1, command);

        let parts = parse_command(command);
        let Some((cmd, args)) = parts.split_first() else {
            error!("Empty startup command at index {}", i);
            continue;
        };
        let mut process = std::process::Command::new(cmd);
        process.args(args);
        let command_str = command.clone();

        std::thread::spawn(move || match process.output() {
            Ok(output) => {
                if output.status.success() {
                    trace!("Startup command completed successfully: {}", command_str);
                } else {
                    error!(
                        "Startup command failed with status {}: {}",
                        output.status, command_str
                    );
                    if !output.stderr.is_empty() {
                        error!("stderr: {}", String::from_utf8_lossy(&output.stderr));
                    }
                }
            }
            Err(e) => {
                error!("Failed to execute startup command '{}': {}", command_str, e);
            }
        });
    }
}

#[cfg(test)]
mod tests {
    use super::parse_command;

    #[test]
    fn startup_arguments_preserve_quoted_groups_and_empty_values() {
        assert_eq!(
            parse_command(r#"helper --empty "" 'two words' pre""fix "it's \"quoted\"""#),
            [
                "helper",
                "--empty",
                "",
                "two words",
                "prefix",
                "it's \"quoted\""
            ],
        );
        assert_eq!(parse_command("helper 'unfinished"), ["helper", "unfinished"]);
        assert_eq!(parse_command("helper '"), ["helper"]);
    }
}
