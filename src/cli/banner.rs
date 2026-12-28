//! The terminal banner shown by `skillbridge init` and `skillbridge --version`:
//! the badger icon drawn with half blocks (`▀`/`▄`) in 24-bit color, and the
//! SKILLBRIDGE wordmark beside it in a six-step silver gradient, with the
//! tagline and version under the wordmark.
//!
//! Plain output (no banner) when stdout is not a terminal, `NO_COLOR` is set
//! or `TERM=dumb`. Narrower than [`WIDE`] columns, the badger goes above the
//! wordmark; narrower than [`MEDIUM`], the badger is followed by plain text.

use super::badger_px::{PX, W};

pub const TAGLINE: &str = "mine any program into proven skills for your own agent";

/// figlet "ANSI Shadow", SKILLBRIDGE (79 columns, 6 rows).
const WORDMARK: [&str; 6] = [
    "███████╗██╗  ██╗██╗██╗     ██╗     ██████╗ ██████╗ ██╗██████╗  ██████╗ ███████╗",
    "██╔════╝██║ ██╔╝██║██║     ██║     ██╔══██╗██╔══██╗██║██╔══██╗██╔════╝ ██╔════╝",
    "███████╗█████╔╝ ██║██║     ██║     ██████╔╝██████╔╝██║██║  ██║██║  ███╗█████╗",
    "╚════██║██╔═██╗ ██║██║     ██║     ██╔══██╗██╔══██╗██║██║  ██║██║   ██║██╔══╝",
    "███████║██║  ██╗██║███████╗███████╗██████╔╝██║  ██║██║██████╔╝╚██████╔╝███████╗",
    "╚══════╝╚═╝  ╚═╝╚═╝╚══════╝╚══════╝╚═════╝ ╚═╝  ╚═╝╚═╝╚═════╝  ╚═════╝ ╚══════╝",
];
const WORDMARK_COLS: usize = 79;

/// Silver, top row to bottom row.
const GRADIENT: [(u8, u8, u8); 6] = [(235, 235, 240), (210, 212, 220), (180, 184, 195), (150, 155, 170), (120, 126, 145), (95, 100, 120)];
const TAGLINE_RGB: (u8, u8, u8) = (140, 146, 160);
const VERSION_RGB: (u8, u8, u8) = (90, 96, 110);

/// Columns between the badger and the wordmark.
const GAP: usize = 3;
/// Badger and wordmark side by side from this width.
pub const WIDE: usize = W + GAP + WORDMARK_COLS;
/// Badger above the wordmark from this width; below it, plain text.
pub const MEDIUM: usize = 80;
/// Rows (half-block lines) of the badger.
pub const ROWS: usize = W / 2;

const RESET: &str = "\x1b[0m";

fn px(x: usize, y: usize) -> Option<(u8, u8, u8)> {
    let v = PX[y * W + x];
    (v != 0).then_some(((v >> 16) as u8, (v >> 8) as u8, v as u8))
}

fn fg((r, g, b): (u8, u8, u8)) -> String {
    format!("\x1b[38;2;{r};{g};{b}m")
}

fn bg((r, g, b): (u8, u8, u8)) -> String {
    format!("\x1b[48;2;{r};{g};{b}m")
}

/// The badger's terminal lines, each exactly `W` columns wide.
pub fn badger_lines() -> Vec<String> {
    (0..ROWS)
        .map(|row| {
            let mut s = String::new();
            for x in 0..W {
                match (px(x, 2 * row), px(x, 2 * row + 1)) {
                    (None, None) => {
                        s.push_str(RESET);
                        s.push(' ');
                    }
                    (None, Some(b)) => {
                        s.push_str(RESET);
                        s.push_str(&fg(b));
                        s.push('▄');
                    }
                    (Some(t), None) => {
                        s.push_str(RESET);
                        s.push_str(&fg(t));
                        s.push('▀');
                    }
                    (Some(t), Some(b)) => {
                        s.push_str(&fg(t));
                        s.push_str(&bg(b));
                        s.push('▀');
                    }
                }
            }
            s.push_str(RESET);
            s
        })
        .collect()
}

fn colored(rgb: (u8, u8, u8), text: &str) -> String {
    format!("{}{text}{RESET}", fg(rgb))
}

/// The text block beside (or under) the badger: wordmark, a blank line,
/// tagline, version.
fn text_lines(version: &str) -> Vec<String> {
    let mut v: Vec<String> = WORDMARK.iter().zip(GRADIENT).map(|(l, c)| colored(c, l)).collect();
    v.push(String::new());
    v.push(colored(TAGLINE_RGB, TAGLINE));
    v.push(colored(VERSION_RGB, &format!("v{version}")));
    v
}

/// The banner for a terminal `width` columns wide (ends with a newline).
pub fn render(width: usize, version: &str) -> String {
    let badger = badger_lines();
    let mut out: Vec<String> = vec![];
    if width >= WIDE {
        let text = text_lines(version);
        // Wordmark top on badger row 4, as in assets/terminal.png.
        let top = (ROWS - WORDMARK.len() - 3) / 2;
        for (i, b) in badger.into_iter().enumerate() {
            match i.checked_sub(top).and_then(|j| text.get(j)) {
                Some(t) if !t.is_empty() => out.push(format!("{b}{}{t}", " ".repeat(GAP))),
                _ => out.push(b),
            }
        }
    } else if width >= MEDIUM {
        out.extend(badger);
        out.push(String::new());
        out.extend(text_lines(version));
    } else {
        out.extend(badger);
        out.push(String::new());
        out.push(format!("\x1b[1m{}SkillBridge{RESET} {}", fg(GRADIENT[0]), colored(VERSION_RGB, &format!("v{version}"))));
        out.push(colored(TAGLINE_RGB, TAGLINE));
    }
    let mut s = out.join("\n");
    s.push('\n');
    s
}

/// How to show the banner: `Some(width)` on a color terminal, `None` for
/// plain output.
pub struct Style;

impl Style {
    pub fn detect() -> Option<usize> {
        use std::io::IsTerminal;
        if !std::io::stdout().is_terminal() || std::env::var_os("NO_COLOR").is_some() || std::env::var("TERM").is_ok_and(|t| t == "dumb") {
            return None;
        }
        Some(term_width())
    }
}

/// The terminal's width in columns: the tty's size, else `COLUMNS`, else 80.
pub fn term_width() -> usize {
    #[cfg(unix)]
    {
        // SAFETY: TIOCGWINSZ only writes a winsize into the struct we pass.
        let mut ws: libc::winsize = unsafe { std::mem::zeroed() };
        if unsafe { libc::ioctl(libc::STDOUT_FILENO, libc::TIOCGWINSZ, &mut ws) } == 0 && ws.ws_col > 0 {
            return ws.ws_col as usize;
        }
    }
    std::env::var("COLUMNS").ok().and_then(|c| c.trim().parse().ok()).filter(|c| *c > 0).unwrap_or(80)
}

/// Visible columns of a line (escape sequences take none).
pub fn visible_width(s: &str) -> usize {
    let mut n = 0;
    let mut esc = false;
    for c in s.chars() {
        if esc {
            if c.is_ascii_alphabetic() {
                esc = false;
            }
        } else if c == '\x1b' {
            esc = true;
        } else {
            n += 1;
        }
    }
    n
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn wide_banner_is_badger_beside_the_wordmark_and_fits() {
        let s = render(WIDE, "0.1.0");
        let lines: Vec<&str> = s.lines().collect();
        assert_eq!(lines.len(), ROWS);
        assert_eq!(WIDE, 118);
        assert!(lines.iter().all(|l| visible_width(l) <= WIDE), "{s}");
        assert_eq!(visible_width(lines[4]), WIDE, "wordmark row 1 is full width");
        assert!(lines[4].contains("\x1b[38;2;235;235;240m███████╗"));
        assert!(lines[9].contains("\x1b[38;2;95;100;120m╚══════╝"));
        assert!(lines[11].contains(TAGLINE) && lines[12].contains("v0.1.0"));
        assert!(s.contains('▀') && s.contains('▄') && s.contains("\x1b[48;2;"));
        // The honey-gold ring is there.
        assert!(PX.iter().filter(|v| **v != 0).any(|v| { let (r, g, b) = ((v >> 16) & 255, (v >> 8) & 255, v & 255); r > 220 && (150..200).contains(&g) && b < 90 }));
    }

    #[test]
    fn narrower_terminals_stack_then_drop_the_wordmark() {
        let m = render(WIDE - 1, "0.1.0");
        let ml: Vec<&str> = m.lines().collect();
        assert_eq!(ml.len(), ROWS + 1 + 6 + 3);
        assert!(ml.iter().all(|l| visible_width(l) <= 80));
        assert!(ml[ROWS + 1].contains("███████╗"));
        let n = render(MEDIUM - 1, "0.1.0");
        assert!(!n.contains("██╗") && n.contains("SkillBridge") && n.contains("v0.1.0") && n.contains(TAGLINE));
        assert!(n.lines().all(|l| visible_width(l) <= 56));
        assert!(badger_lines().iter().all(|l| visible_width(l) == W));
    }
}
