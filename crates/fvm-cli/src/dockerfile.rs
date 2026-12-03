//! The part of the Dockerfile language `fvm build` runs.
//!
//! One stage, built in a VM: `FROM`, `RUN`, `COPY` and `ADD` of local
//! files, `ENV`, `ARG`, `WORKDIR`, `USER`, and the settings an image records
//! (`LABEL`, `EXPOSE`, `CMD`, `ENTRYPOINT`). Anything else is reported and
//! skipped, so a Dockerfile written for Docker usually builds unchanged.

use std::collections::HashMap;

/// A command as `RUN`, `CMD` and `ENTRYPOINT` take it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Command {
    /// `RUN apt-get update`: run by `/bin/sh -c`.
    Shell(String),
    /// `RUN ["apt-get", "update"]`: run as given.
    Exec(Vec<String>),
}

impl Command {
    /// The program and arguments to run.
    pub(crate) fn argv(&self) -> Vec<String> {
        match self {
            Self::Shell(line) => vec!["/bin/sh".into(), "-c".into(), line.clone()],
            Self::Exec(argv) => argv.clone(),
        }
    }
}

/// One instruction, with `$VAR` references still in place.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Instruction {
    From(String),
    Run(Command),
    Copy {
        sources: Vec<String>,
        dest: String,
        chown: Option<String>,
    },
    Env(Vec<(String, String)>),
    Arg(String, Option<String>),
    Workdir(String),
    User(String),
    Label(Vec<(String, String)>),
    Expose(Vec<String>),
    Cmd(Command),
    Entrypoint(Command),
    /// Understood by Docker, not used by fvm (e.g. `VOLUME`).
    Skipped(String),
}

/// A line of the file that cannot be read.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ParseError {
    pub(crate) line: usize,
    pub(crate) message: String,
}

impl std::fmt::Display for ParseError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "line {}: {}", self.line, self.message)
    }
}

/// Parses a Dockerfile into instructions, each with its first line number.
pub(crate) fn parse(text: &str) -> Result<Vec<(usize, Instruction)>, ParseError> {
    let mut instructions = Vec::new();
    let mut pending = String::new();
    let mut start = 0;
    for (index, raw) in text.lines().enumerate() {
        let line = raw.trim();
        if pending.is_empty() && (line.is_empty() || line.starts_with('#')) {
            continue;
        }
        if pending.is_empty() {
            start = index + 1;
        } else if line.starts_with('#') {
            // Comments inside a continued instruction are dropped.
            continue;
        }
        if let Some(body) = line.strip_suffix('\\') {
            pending.push_str(body);
            pending.push(' ');
            continue;
        }
        pending.push_str(line);
        let parsed = instruction(pending.trim()).map_err(|message| ParseError {
            line: start,
            message,
        })?;
        instructions.push((start, parsed));
        pending.clear();
    }
    if !pending.trim().is_empty() {
        return Err(ParseError {
            line: start,
            message: "the file ends inside an instruction".into(),
        });
    }
    let froms = instructions
        .iter()
        .filter(|(_, instruction)| matches!(instruction, Instruction::From(_)))
        .count();
    if froms != 1 {
        return Err(ParseError {
            line: 1,
            message: if froms == 0 {
                "a FROM is required".into()
            } else {
                "multi-stage builds (more than one FROM) are not supported".into()
            },
        });
    }
    Ok(instructions)
}

fn instruction(line: &str) -> Result<Instruction, String> {
    let (keyword, rest) = line
        .split_once(char::is_whitespace)
        .map_or((line, ""), |(keyword, rest)| (keyword, rest.trim()));
    let keyword = keyword.to_ascii_uppercase();
    let needs_args = |what: &str| {
        if rest.is_empty() {
            Err(format!("{what} needs arguments"))
        } else {
            Ok(())
        }
    };
    Ok(match keyword.as_str() {
        "FROM" => {
            needs_args("FROM")?;
            let mut words = rest
                .split_whitespace()
                .filter(|word| !word.starts_with("--"));
            let image = words.next().ok_or("FROM needs an image")?.to_owned();
            Instruction::From(image)
        }
        "RUN" => {
            needs_args("RUN")?;
            Instruction::Run(command(rest)?)
        }
        "CMD" => Instruction::Cmd(command(rest)?),
        "ENTRYPOINT" => Instruction::Entrypoint(command(rest)?),
        "COPY" | "ADD" => {
            needs_args(&keyword)?;
            let mut chown = None;
            let mut words: Vec<String> = Vec::new();
            let body = if rest.starts_with('[') {
                rest.to_owned()
            } else {
                let mut kept = Vec::new();
                for word in rest.split_whitespace() {
                    if let Some(owner) = word.strip_prefix("--chown=") {
                        chown = Some(owner.to_owned());
                    } else if word.starts_with("--from=") {
                        return Err(
                            "COPY --from needs multi-stage builds, which fvm does not run".into(),
                        );
                    } else if word.starts_with("--") {
                        // --chmod, --link and the like: nothing to do in a VM.
                    } else {
                        kept.push(word);
                    }
                }
                kept.join(" ")
            };
            if body.starts_with('[') {
                words = json_array(&body)?;
            } else {
                words.extend(body.split_whitespace().map(str::to_owned));
            }
            if words.len() < 2 {
                return Err(format!("{keyword} needs a source and a destination"));
            }
            if keyword == "ADD" && words.iter().any(|word| word.contains("://")) {
                return Err("ADD from a URL is not supported; download it in a RUN".into());
            }
            let dest = words.pop().unwrap_or_default();
            Instruction::Copy {
                sources: words,
                dest,
                chown,
            }
        }
        "ENV" => {
            needs_args("ENV")?;
            Instruction::Env(pairs(rest, true)?)
        }
        "LABEL" => {
            needs_args("LABEL")?;
            Instruction::Label(pairs(rest, false)?)
        }
        "ARG" => {
            needs_args("ARG")?;
            match rest.split_once('=') {
                Some((name, value)) => {
                    Instruction::Arg(name.trim().to_owned(), Some(unquote(value.trim())))
                }
                None => Instruction::Arg(rest.to_owned(), None),
            }
        }
        "WORKDIR" => {
            needs_args("WORKDIR")?;
            Instruction::Workdir(unquote(rest))
        }
        "USER" => {
            needs_args("USER")?;
            Instruction::User(rest.to_owned())
        }
        "EXPOSE" => Instruction::Expose(
            rest.split_whitespace()
                .map(|port| {
                    if port.contains('/') {
                        port.to_owned()
                    } else {
                        format!("{port}/tcp")
                    }
                })
                .collect(),
        ),
        "VOLUME" | "STOPSIGNAL" | "HEALTHCHECK" | "SHELL" | "ONBUILD" | "MAINTAINER" => {
            Instruction::Skipped(keyword)
        }
        other => return Err(format!("unknown instruction {other}")),
    })
}

/// `["a", "b"]` or a shell line.
fn command(rest: &str) -> Result<Command, String> {
    if rest.starts_with('[') {
        json_array(rest).map(Command::Exec)
    } else {
        Ok(Command::Shell(rest.to_owned()))
    }
}

fn json_array(text: &str) -> Result<Vec<String>, String> {
    serde_json::from_str::<Vec<String>>(text).map_err(|err| format!("invalid JSON array: {err}"))
}

/// `KEY=VALUE KEY2="two words"`, or the legacy `KEY value with spaces`
/// when `legacy` allows it.
fn pairs(text: &str, legacy: bool) -> Result<Vec<(String, String)>, String> {
    let words = split_words(text)?;
    if legacy && !words.first().is_some_and(|word| word.contains('=')) {
        let (key, value) = text
            .split_once(char::is_whitespace)
            .ok_or_else(|| format!("`{text}` has no value"))?;
        return Ok(vec![(key.to_owned(), unquote(value.trim()))]);
    }
    words
        .into_iter()
        .map(|word| {
            word.split_once('=')
                .map(|(key, value)| (key.to_owned(), value.to_owned()))
                .ok_or_else(|| format!("`{word}` is not KEY=VALUE"))
        })
        .collect()
}

/// Splits on spaces outside quotes, removing the quotes.
fn split_words(text: &str) -> Result<Vec<String>, String> {
    let mut words = Vec::new();
    let mut word = String::new();
    let mut quote: Option<char> = None;
    let mut chars = text.chars();
    while let Some(c) = chars.next() {
        match (quote, c) {
            (Some(open), c) if c == open => quote = None,
            (None, '"' | '\'') => quote = Some(c),
            (_, '\\') => {
                if let Some(next) = chars.next() {
                    word.push(next);
                }
            }
            (None, c) if c.is_whitespace() => {
                if !word.is_empty() {
                    words.push(std::mem::take(&mut word));
                }
            }
            (_, c) => word.push(c),
        }
    }
    if quote.is_some() {
        return Err("unterminated quote".into());
    }
    if !word.is_empty() {
        words.push(word);
    }
    Ok(words)
}

fn unquote(text: &str) -> String {
    split_words(text)
        .ok()
        .filter(|words| words.len() == 1)
        .and_then(|mut words| words.pop())
        .unwrap_or_else(|| text.to_owned())
}

/// Replaces `$NAME` and `${NAME}` (with `${NAME:-default}`) from `vars`;
/// unknown names become empty, as in Docker.
pub(crate) fn substitute(text: &str, vars: &HashMap<String, String>) -> String {
    let mut out = String::with_capacity(text.len());
    let mut chars = text.chars().peekable();
    while let Some(c) = chars.next() {
        if c == '\\' && chars.peek() == Some(&'$') {
            out.push('$');
            chars.next();
            continue;
        }
        if c != '$' {
            out.push(c);
            continue;
        }
        if chars.peek() == Some(&'{') {
            chars.next();
            let mut inner = String::new();
            for c in chars.by_ref() {
                if c == '}' {
                    break;
                }
                inner.push(c);
            }
            let (name, default) = match inner.split_once(":-") {
                Some((name, default)) => (name.to_owned(), Some(default.to_owned())),
                None => (inner, None),
            };
            match vars.get(&name).filter(|value| !value.is_empty()) {
                Some(value) => out.push_str(value),
                None => out.push_str(&default.unwrap_or_default()),
            }
            continue;
        }
        let mut name = String::new();
        while let Some(&c) = chars.peek() {
            if c.is_ascii_alphanumeric() || c == '_' {
                name.push(c);
                chars.next();
            } else {
                break;
            }
        }
        if name.is_empty() {
            out.push('$');
        } else {
            out.push_str(vars.get(&name).map_or("", String::as_str));
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    const FILE: &str = r#"
# A pentest box.
ARG FLAVOR=headless
FROM kalilinux/kali-rolling
ENV DEBIAN_FRONTEND=noninteractive TOOLS="nmap sqlmap"
RUN apt-get update && \
    # comments inside are dropped
    apt-get install -y $TOOLS
COPY --chown=root:root ./scripts /opt/scripts
ADD notes.txt /root/
WORKDIR /opt
USER root
LABEL org.example.purpose="pentest lab"
EXPOSE 8080 53/udp
CMD ["bash"]
VOLUME /data
"#;

    #[test]
    fn parses_a_typical_file() {
        let parsed = parse(FILE).expect("parses");
        let kinds: Vec<&Instruction> = parsed.iter().map(|(_, i)| i).collect();
        assert_eq!(
            kinds[0],
            &Instruction::Arg("FLAVOR".into(), Some("headless".into()))
        );
        assert_eq!(
            kinds[1],
            &Instruction::From("kalilinux/kali-rolling".into())
        );
        assert_eq!(
            kinds[2],
            &Instruction::Env(vec![
                ("DEBIAN_FRONTEND".into(), "noninteractive".into()),
                ("TOOLS".into(), "nmap sqlmap".into()),
            ])
        );
        assert_eq!(
            kinds[3],
            &Instruction::Run(Command::Shell(
                "apt-get update &&  apt-get install -y $TOOLS".into()
            ))
        );
        assert_eq!(
            kinds[4],
            &Instruction::Copy {
                sources: vec!["./scripts".into()],
                dest: "/opt/scripts".into(),
                chown: Some("root:root".into()),
            }
        );
        assert_eq!(
            kinds[8],
            &Instruction::Label(vec![("org.example.purpose".into(), "pentest lab".into())])
        );
        assert_eq!(
            kinds[9],
            &Instruction::Expose(vec!["8080/tcp".into(), "53/udp".into()])
        );
        assert_eq!(
            kinds[10],
            &Instruction::Cmd(Command::Exec(vec!["bash".into()]))
        );
        assert_eq!(kinds[11], &Instruction::Skipped("VOLUME".into()));
        // Line numbers point at the first line of each instruction.
        assert_eq!(parsed[3].0, 6);
    }

    #[test]
    fn rejects_what_fvm_cannot_build() {
        assert!(parse("RUN true").is_err());
        assert!(parse("FROM a\nFROM b").is_err());
        assert!(parse("FROM a\nCOPY --from=x /a /b").is_err());
        assert!(parse("FROM a\nADD https://example.com/x /x").is_err());
        assert!(parse("FROM a\nFROBNICATE").is_err());
        assert!(parse("FROM a\nRUN echo \\").is_err());
    }

    #[test]
    fn legacy_env_takes_the_rest_of_the_line() {
        let parsed = parse("FROM a\nENV GREETING hello world").expect("parses");
        assert_eq!(
            parsed[1].1,
            Instruction::Env(vec![("GREETING".into(), "hello world".into())])
        );
    }

    #[test]
    fn substitutes_variables() {
        let vars = HashMap::from([("HOME".to_owned(), "/root".to_owned())]);
        assert_eq!(substitute("$HOME/bin", &vars), "/root/bin");
        assert_eq!(substitute("${HOME}x", &vars), "/rootx");
        assert_eq!(substitute("${NOPE:-/opt}", &vars), "/opt");
        assert_eq!(substitute("$NOPE.", &vars), ".");
        assert_eq!(substitute("\\$HOME", &vars), "$HOME");
        assert_eq!(substitute("cost $", &vars), "cost $");
    }
}
