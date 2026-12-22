//! `column`: lays text out in columns, as util-linux's `column` does.
//! `-t` makes a table of each line's fields (split on runs of whitespace, or
//! on any character of `-s`), padded to the widest cell and joined by `-o`
//! (two spaces by default). Without `-t` the lines fill as many columns as
//! fit in `-c` characters (80), down then across (`-x`: across then down).
//! Empty lines are left out.

use std::io::{self, Write};

use unicode_width::UnicodeWidthStr;

use crate::builtin_io::{BROKEN_PIPE_STATUS, os_error_text};
use crate::tool::{Io, broken_pipe, tool, unknown_option};

tool!(Column, "column", "columnate lists", run);

const TAB: usize = 8;

struct Options {
    table: bool,
    seps: Option<String>,
    out_sep: String,
    width: usize,
    across: bool,
}

/// Runs `column`; returns the status.
/// @param io: the command's streams. @param args: the command line.
fn run(io: &mut Io, args: &[&str]) -> u8 {
    let mut o = Options { table: false, seps: None, out_sep: "  ".to_owned(), width: 80, across: false };
    let mut files = Vec::new();
    let mut i = 0;
    while i < args.len() {
        let a = args[i];
        i += 1;
        if !a.starts_with('-') || a == "-" {
            files.push(a);
            continue;
        }
        let (key, inline) = match a.strip_prefix("--") {
            Some(long) => match long.split_once('=') {
                Some((k, v)) => (k.to_owned(), Some(v.to_owned())),
                None => (long.to_owned(), None),
            },
            None => (a[1..2].to_owned(), (a.len() > 2).then(|| a[2..].to_owned())),
        };
        let mut value = || {
            inline.clone().or_else(|| {
                i += 1;
                args.get(i - 1).map(|s| (*s).to_owned())
            })
        };
        match key.as_str() {
            "t" | "table" => o.table = true,
            "x" | "fillrows" => o.across = true,
            "s" | "separator" => o.seps = value(),
            "o" | "output-separator" => o.out_sep = value().unwrap_or_default(),
            "c" | "output-width" => match value().and_then(|v| v.parse().ok()) {
                Some(w) => o.width = w,
                None => {
                    io.complain("column", "invalid columns argument");
                    return 1;
                }
            },
            _ => {
                return io.refuse(1, &format!("column: {}", unknown_option(a, "")));
            }
        }
    }
    if files.is_empty() {
        files.push("-");
    }
    let mut lines = Vec::new();
    for name in files {
        match io.read_all(name) {
            Ok(bytes) => {
                let text = String::from_utf8_lossy(&bytes).into_owned();
                lines.extend(text.lines().filter(|l| !l.trim().is_empty()).map(str::to_owned));
            }
            Err(e) => {
                io.complain("column", &format!("{name}: {}", os_error_text(&e)));
                return 1;
            }
        }
    }
    let result = if o.table { table(&mut io.out, &lines, &o) } else { fill(&mut io.out, &lines, &o) };
    match result {
        Ok(()) => 0,
        Err(e) if broken_pipe(&e) => BROKEN_PIPE_STATUS,
        Err(_) => 1,
    }
}

fn table(out: &mut impl Write, lines: &[String], o: &Options) -> io::Result<()> {
    let rows: Vec<Vec<&str>> = lines
        .iter()
        .map(|l| match &o.seps {
            Some(seps) => l.split(|c| seps.contains(c)).collect(),
            None => l.split_whitespace().collect(),
        })
        .collect();
    let mut widths: Vec<usize> = Vec::new();
    for row in &rows {
        for (j, cell) in row.iter().enumerate() {
            let w = cell.width();
            if j == widths.len() {
                widths.push(w);
            } else {
                widths[j] = widths[j].max(w);
            }
        }
    }
    for row in rows {
        let mut line = String::new();
        for (j, cell) in row.iter().enumerate() {
            line.push_str(cell);
            if j + 1 < row.len() {
                line.push_str(&" ".repeat(widths[j] - cell.width()));
                line.push_str(&o.out_sep);
            }
        }
        writeln!(out, "{line}")?;
    }
    Ok(())
}

fn fill(out: &mut impl Write, lines: &[String], o: &Options) -> io::Result<()> {
    if lines.is_empty() {
        return Ok(());
    }
    // Each column is the longest item rounded up past it to a tab stop.
    let longest = lines.iter().map(|l| l.width()).max().unwrap_or(0);
    let col = (longest + TAB) & !(TAB - 1);
    let cols = o.width / col;
    if cols <= 1 {
        for l in lines {
            writeln!(out, "{l}")?;
        }
        return Ok(());
    }
    let rows = lines.len().div_ceil(cols);
    for r in 0..rows {
        let mut line = String::new();
        let items: Vec<&String> = (0..cols).filter_map(|c| lines.get(if o.across { r * cols + c } else { c * rows + r })).collect();
        for (k, item) in items.iter().enumerate() {
            line.push_str(item);
            if k + 1 < items.len() {
                let mut at = item.width();
                while at < col {
                    line.push('\t');
                    at = (at + TAB) & !(TAB - 1);
                }
            }
        }
        writeln!(out, "{line}")?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::{Options, fill, table};

    fn opts() -> Options {
        Options { table: true, seps: None, out_sep: "  ".to_owned(), width: 80, across: false }
    }

    fn lines(text: &str) -> Vec<String> {
        text.lines().map(str::to_owned).collect()
    }

    #[test]
    fn tables_pad_to_the_widest_cell() {
        let mut out = Vec::new();
        table(&mut out, &lines("name size kind\nalpha 10 file\nb 2000 dir"), &opts()).unwrap();
        assert_eq!(String::from_utf8(out).unwrap(), "name   size  kind\nalpha  10    file\nb      2000  dir\n");
        let mut out = Vec::new();
        let o = Options { seps: Some(",".into()), out_sep: " | ".into(), ..opts() };
        table(&mut out, &lines("a,b,c\nlonger,x,y"), &o).unwrap();
        assert_eq!(String::from_utf8(out).unwrap(), "a      | b | c\nlonger | x | y\n");
    }

    #[test]
    fn lists_fill_columns_down_then_across() {
        let mut out = Vec::new();
        fill(&mut out, &lines("a\nb\nc\nd"), &Options { width: 10, ..opts() }).unwrap();
        assert_eq!(String::from_utf8(out).unwrap(), "a\nb\nc\nd\n");
        let mut out = Vec::new();
        fill(&mut out, &lines("a\nb\nc\nd"), &Options { width: 80, ..opts() }).unwrap();
        assert_eq!(String::from_utf8(out).unwrap(), "a\tb\tc\td\n");
    }
}
