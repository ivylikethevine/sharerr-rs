//! Move a range of lines out of one Rust file and append them to another,
//! optionally removing a fixed indent from each moved line: the mechanical
//! half of splitting an inline `mod tests { ... }` or a group of items out
//! into a file of its own.
//!
//! A line that begins inside a string literal (plain or raw) is never
//! re-indented, so a multi-line string's contents move byte for byte. A
//! dedent that would remove anything but spaces from a code line is refused
//! before either file is written.
//!
//! Run from the repo root:
//!
//! ```text
//! cargo run --manifest-path scripts/scratch/move-lines/Cargo.toml \
//!     --target-dir local/move-lines -- SRC FIRST LAST DEST [--dedent N]
//! ```
//!
//! FIRST and LAST are 1-based and inclusive. DEST is created when missing and
//! appended to otherwise.

use std::fs;
use std::process::ExitCode;

#[derive(Clone, Copy, PartialEq)]
enum State {
    Code,
    Str,
    RawStr(usize),
    BlockComment(usize),
}

/// The lexer state at the start of each line, so string interiors are known.
fn line_start_states(lines: &[&str]) -> Vec<State> {
    let mut state = State::Code;
    let mut out = Vec::with_capacity(lines.len());
    for line in lines {
        out.push(state);
        let c: Vec<char> = line.chars().collect();
        let mut i = 0;
        while i < c.len() {
            match state {
                State::Code => {
                    if c[i] == '/' && c.get(i + 1) == Some(&'/') {
                        break;
                    } else if c[i] == '/' && c.get(i + 1) == Some(&'*') {
                        state = State::BlockComment(1);
                        i += 2;
                        continue;
                    } else if c[i] == '"' {
                        let mut hashes = 0;
                        while hashes < i && c[i - 1 - hashes] == '#' {
                            hashes += 1;
                        }
                        let r = i.checked_sub(hashes + 1).map(|j| (j, c[j]));
                        let is_raw = matches!(r, Some((j, 'r'))
                            if j == 0 || !(c[j - 1].is_alphanumeric() || c[j - 1] == '_') || c[j - 1] == 'b');
                        state = if is_raw {
                            State::RawStr(hashes)
                        } else {
                            State::Str
                        };
                    } else if c[i] == '\'' {
                        if c.get(i + 1) == Some(&'\\') {
                            // Past the escaped character, so `'\''` closes on its last quote.
                            i += 3;
                            while i < c.len() && c[i] != '\'' {
                                i += 1;
                            }
                        } else if c.get(i + 2) == Some(&'\'') {
                            i += 2;
                        }
                    }
                }
                State::Str => {
                    if c[i] == '\\' {
                        i += 1;
                    } else if c[i] == '"' {
                        state = State::Code;
                    }
                }
                State::RawStr(n) => {
                    if c[i] == '"' && (1..=n).all(|k| c.get(i + k) == Some(&'#')) {
                        state = State::Code;
                        i += n;
                    }
                }
                State::BlockComment(d) => {
                    if c[i] == '/' && c.get(i + 1) == Some(&'*') {
                        state = State::BlockComment(d + 1);
                        i += 1;
                    } else if c[i] == '*' && c.get(i + 1) == Some(&'/') {
                        state = if d == 1 {
                            State::Code
                        } else {
                            State::BlockComment(d - 1)
                        };
                        i += 1;
                    }
                }
            }
            i += 1;
        }
    }
    out
}

fn run(args: &[String]) -> Result<(), String> {
    let usage = "usage: move-lines SRC FIRST LAST DEST [--dedent N]";
    let [src, first, last, dest, rest @ ..] = args else {
        return Err(usage.into());
    };
    let dedent = match rest {
        [] => 0,
        [flag, n] if flag == "--dedent" => n.parse().map_err(|_| usage.to_owned())?,
        _ => return Err(usage.into()),
    };
    let first: usize = first.parse().map_err(|_| usage.to_owned())?;
    let last: usize = last.parse().map_err(|_| usage.to_owned())?;

    let text = fs::read_to_string(src).map_err(|e| format!("{src}: {e}"))?;
    let lines: Vec<&str> = text.lines().collect();
    if first == 0 || first > last || last > lines.len() {
        return Err(format!(
            "{src}: range {first}..={last} outside 1..={}",
            lines.len()
        ));
    }
    let states = line_start_states(&lines);
    let pad = " ".repeat(dedent);

    let mut moved = String::new();
    for n in first..=last {
        let line = lines[n - 1];
        let in_string = matches!(states[n - 1], State::Str | State::RawStr(_));
        let out = if in_string || dedent == 0 {
            line
        } else if line.trim().is_empty() {
            ""
        } else if let Some(stripped) = line.strip_prefix(&pad) {
            stripped
        } else {
            return Err(format!("{src}:{n}: fewer than {dedent} leading spaces"));
        };
        moved.push_str(out);
        moved.push('\n');
    }

    let mut kept = String::new();
    for (i, line) in lines.iter().enumerate() {
        if i + 1 < first || i + 1 > last {
            kept.push_str(line);
            kept.push('\n');
        }
    }

    let mut target = fs::read_to_string(dest).unwrap_or_default();
    target.push_str(&moved);
    fs::write(dest, target).map_err(|e| format!("{dest}: {e}"))?;
    fs::write(src, kept).map_err(|e| format!("{src}: {e}"))?;
    println!(
        "moved {} lines {src}:{first}..={last} -> {dest}",
        last - first + 1
    );
    Ok(())
}

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    match run(&args) {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("move-lines: {e}");
            ExitCode::FAILURE
        }
    }
}
