//! GNU-style option scanning for the in-process builtins.
//!
//! Options may come anywhere before `--`; `-` alone is an operand. Short
//! options cluster (`-qn5`); one that takes a value uses the rest of its
//! cluster or the next argument, even one starting with `-`. Long options
//! match by any unambiguous prefix and take a value after `=` or as the next
//! argument (an optional value only after `=`). Errors are the message after
//! `<command>: `; an ambiguous prefix lists its possibilities in [`Spec::long`]'s
//! order, as glibc lists them in the order of a tool's `long_options`.

/// What a builtin accepts.
pub(crate) struct Spec {
    /// Short options that take no value.
    pub flags: &'static str,
    /// Short options that take a value; two colons after one say it is optional: given only in the same argument (`-i{}`).
    pub valued: &'static str,
    /// Long options: name, and whether it takes a value; in the order of the
    /// GNU tool's `long_options`, which ambiguity errors list them in.
    pub long: &'static [(&'static str, bool)],
    /// Long options (listed in `long` as taking no value) whose value is
    /// optional: given only after `=`, never as the next argument.
    pub optional: &'static [&'static str],
}

/// One scanned argument.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Item {
    Short(char, Option<String>),
    /// The long option's full name, and its value if it takes one.
    Long(&'static str, Option<String>),
    Operand(String),
}

/// Scans `args` by `spec`, in order. Scanning stops at the first error,
/// which comes last, so a caller acting in order sees what came before it
/// (GNU tools act on `--help` even when a bad option follows).
pub(crate) fn scan(args: &[&str], spec: &Spec) -> Vec<Result<Item, String>> {
    scan_with_end(args, spec).0
}

/// [`scan`], also giving how many items came before the `--` that ended the
/// options, if one did (some commands read an operand differently on each
/// side of it).
pub(crate) fn scan_with_end(args: &[&str], spec: &Spec) -> (Vec<Result<Item, String>>, Option<usize>) {
    let mut items = Vec::with_capacity(args.len());
    let mut end = None;
    let error = scan_into(args, spec, &mut items, &mut Vec::new(), &mut end, false).err();
    (items.into_iter().map(Ok).chain(error.map(Err)).collect(), end)
}

/// [`scan`], each item with the index in `args` of the argument it starts
/// in (`-12` gives two items from one argument; `-n 5` one item).
pub(crate) fn scan_with_origins(args: &[&str], spec: &Spec) -> Vec<Result<(usize, Item), String>> {
    let mut items = Vec::with_capacity(args.len());
    let mut origins = Vec::with_capacity(args.len());
    let error = scan_into(args, spec, &mut items, &mut origins, &mut None, false).err();
    origins.resize(items.len(), args.len());
    origins.into_iter().zip(items).map(Ok).chain(error.map(Err)).collect()
}

/// [`scan`] for a command whose options end at its first operand, as a
/// leading `+` in a GNU option string makes them (`timeout 5 ls -l`: `-l`
/// is `ls`'s). Also gives the index in `args` of that operand (after a
/// `--` that ended the options), or `args.len()`.
pub(crate) fn scan_to_operand(args: &[&str], spec: &Spec) -> (Vec<Result<Item, String>>, usize) {
    let mut items = Vec::with_capacity(args.len());
    let (first, error) = match scan_into(args, spec, &mut items, &mut Vec::new(), &mut None, true) {
        Ok(first) => (first, None),
        Err(e) => (args.len(), Some(e)),
    };
    (items.into_iter().map(Ok).chain(error.map(Err)).collect(), first)
}

/// `option`'s `value` looked up in `table` as GNU's argmatch does: a name or
/// a prefix of names that all mean the same. The error lists every valid
/// name, synonyms (neighbours with the same meaning) on one line.
pub(crate) fn argmatch<T: Copy + PartialEq>(option: &str, value: &str, table: &[(&str, T)]) -> Result<T, String> {
    if let Some(&(_, found)) = table.iter().find(|(name, _)| *name == value) {
        return Ok(found);
    }
    let mut matches = table.iter().filter(|(name, _)| name.starts_with(value)).map(|&(_, t)| t);
    let problem = match matches.next() {
        Some(first) if matches.all(|t| t == first) => return Ok(first),
        Some(_) => "ambiguous",
        None => "invalid",
    };
    let mut valid = String::new();
    for (i, (name, t)) in table.iter().enumerate() {
        let synonym = i > 0 && table[i - 1].1 == *t;
        valid.push_str(&if synonym { format!(", '{name}'") } else { format!("\n  - '{name}'") });
    }
    Err(format!("{problem} argument '{value}' for '{option}'\nValid arguments are:{valid}"))
}

/// @param args: arguments. @param spec: option spec. @param items: scanned items.
/// @param origins: argument index per item. @param end: options end. @param stop: stop at operand.
fn scan_into(
    args: &[&str],
    spec: &Spec,
    items: &mut Vec<Item>,
    origins: &mut Vec<usize>,
    end: &mut Option<usize>,
    stop: bool,
) -> Result<usize, String> {
    let mut i = 0;
    let mut start = 0;
    let mut options_ended = false;
    while i < args.len() {
        origins.resize(items.len(), start);
        start = i;
        let arg = args[i];
        i += 1;
        if stop && (options_ended || arg == "-" || !arg.starts_with('-')) {
            return Ok(i - 1);
        } else if options_ended || arg == "-" || !arg.starts_with('-') {
            items.push(Item::Operand(arg.to_string()));
        } else if arg == "--" {
            options_ended = true;
            *end = Some(items.len());
        } else if let Some(long) = arg.strip_prefix("--") {
            let (name, inline) = match long.split_once('=') {
                Some((n, v)) => (n, Some(v)),
                None => (long, None),
            };
            let mut exact = None;
            for entry in spec.long {
                if entry.0 == name {
                    exact = Some(entry);
                    break;
                }
            }
            let mut matches: Vec<_> = Vec::new();
            for entry in spec.long {
                if entry.0.starts_with(name) {
                    matches.push(entry);
                }
            }
            let mut groups: Vec<&str> = Vec::new();
            for (l, _) in &matches {
                let mut alias = false;
                for g in &groups {
                    if *g == *l
                        || matches!(
                            (*g, *l),
                            ("color", "colour")
                                | ("colour", "color")
                                | ("fixed-regexp", "fixed-strings")
                                | ("fixed-strings", "fixed-regexp")
                        )
                    {
                        alias = true;
                    }
                }
                if !alias {
                    groups.push(l);
                }
            }
            let &(full, takes_value) = match (exact, groups.as_slice()) {
                (Some(exact), _) => exact,
                (None, [_]) => matches[0],
                (None, []) => return Err(format!("unrecognized option '--{long}'")),
                (None, _) => {
                    let mut list = String::new();
                    for (l, _) in &matches {
                        if name.is_empty() || *l != "fixed-strings" {
                            list.push_str(&format!(" '--{l}'"));
                        }
                    }
                    return Err(format!("option '--{long}' is ambiguous; possibilities:{list}"));
                }
            };
            let value = match (takes_value, inline) {
                (true, Some(v)) => Some(v.to_string()),
                (true, None) => {
                    let Some(v) = args.get(i) else {
                        return Err(format!("option '--{full}' requires an argument"));
                    };
                    i += 1;
                    Some((*v).to_string())
                }
                (false, Some(v)) if spec.optional.contains(&full) => Some(v.to_string()),
                (false, Some(_)) => return Err(format!("option '--{full}' doesn't allow an argument")),
                (false, None) => None,
            };
            items.push(Item::Long(full, value));
        } else {
            let cluster = &arg[1..];
            for (at, c) in cluster.char_indices() {
                let valued = spec.valued.split_once(c).filter(|_| c != ':');
                if let Some((_, after)) = valued {
                    let attached = &cluster[at + c.len_utf8()..];
                    let value = if attached.is_empty() && after.starts_with("::") {
                        items.push(Item::Short(c, None));
                        break;
                    } else if attached.is_empty() {
                        let Some(v) = args.get(i) else {
                            return Err(format!("option requires an argument -- '{c}'"));
                        };
                        i += 1;
                        (*v).to_string()
                    } else {
                        attached.to_string()
                    };
                    items.push(Item::Short(c, Some(value)));
                    break;
                } else if spec.flags.contains(c) {
                    items.push(Item::Short(c, None));
                } else {
                    return Err(format!("invalid option -- '{c}'"));
                }
            }
        }
    }
    origins.resize(items.len(), start);
    Ok(args.len())
}

#[cfg(test)]
mod tests {
    use super::*;
    use Item::{Long, Operand, Short};

    const SPEC: Spec = Spec {
        flags: "qv",
        valued: "n",
        optional: &["color"],
        long: &[("color", false), ("lines", true), ("quiet", false), ("verbose", false), ("version", false)],
    };

    fn s(c: char, v: Option<&str>) -> Item {
        Short(c, v.map(String::from))
    }

    fn all(args: &[&str]) -> Result<Vec<Item>, String> {
        scan(args, &SPEC).into_iter().collect()
    }

    /// Synonyms share a line in the error and do not make a prefix
    /// ambiguous; different meanings do.
    #[test]
    fn argmatch_groups_synonyms_as_gnu_does() {
        let table = [("quiet", 'C'), ("silent", 'C'), ("diagnose-first", 'c')];
        assert_eq!(argmatch("--check", "s", &table), Ok('C'));
        assert_eq!(argmatch("--check", "quiet", &table), Ok('C'));
        let both = [("silent", 'C'), ("sullen", 'C'), ("strict", 's')];
        assert_eq!(argmatch("--x", "su", &both), Ok('C'));
        assert_eq!(
            argmatch("--x", "s", &both),
            Err("ambiguous argument 's' for '--x'\nValid arguments are:\n  - 'silent', 'sullen'\n  - 'strict'".to_string())
        );
        assert_eq!(
            argmatch("--check", "foo", &table),
            Err("invalid argument 'foo' for '--check'\nValid arguments are:\n  - 'quiet', 'silent'\n  - 'diagnose-first'".to_string())
        );
    }

    #[test]
    fn scans_gnu_forms() {
        assert_eq!(
            all(&["-qn5", "f", "-n", "-2", "--lines=3", "--lin", "4", "--quiet", "-", "--", "-v"]),
            Ok(vec![
                s('q', None),
                s('n', Some("5")),
                Operand("f".into()),
                s('n', Some("-2")),
                Long("lines", Some("3".into())),
                Long("lines", Some("4".into())),
                Long("quiet", None),
                Operand("-".into()),
                Operand("-v".into()),
            ])
        );
        assert_eq!(all(&["--verbose"]), Ok(vec![Long("verbose", None)]));
    }

    /// With options ending at the first operand, what follows it is left
    /// unscanned, `--` included; a `--` before it ends the options.
    #[test]
    fn options_can_end_at_the_first_operand() {
        let (items, first) = scan_to_operand(&["-q", "--lines=2", "cmd", "-v", "--"], &SPEC);
        assert_eq!(items, vec![Ok(s('q', None)), Ok(Long("lines", Some("2".into())))]);
        assert_eq!(first, 2);
        assert_eq!(scan_to_operand(&["-v", "--", "-q"], &SPEC), (vec![Ok(s('v', None))], 2));
        assert_eq!(scan_to_operand(&["-", "-q"], &SPEC), (vec![], 0));
        assert_eq!(scan_to_operand(&["-q"], &SPEC), (vec![Ok(s('q', None))], 1));
        let (items, _) = scan_to_operand(&["-x", "cmd"], &SPEC);
        assert_eq!(items, vec![Err("invalid option -- 'x'".to_string())]);
    }

    /// An optional value comes only after `=`; the next argument stays an
    /// operand.
    #[test]
    fn optional_values_need_an_equals_sign() {
        assert_eq!(
            all(&["--color", "v", "--col=x", "--color="]),
            Ok(vec![Long("color", None), Operand("v".into()), Long("color", Some("x".into())), Long("color", Some(String::new())),])
        );
    }

    /// Where `--` ended the options, as a count of the items before it; a
    /// `--` taken as a value or after the end is no end.
    #[test]
    fn reports_where_options_ended() {
        let (items, end) = scan_with_end(&["-q", "a", "--", "-v", "b"], &SPEC);
        assert_eq!(items.len(), 4);
        assert_eq!(end, Some(2));
        assert_eq!(scan_with_end(&["-n", "--", "a"], &SPEC).1, None);
        assert_eq!(scan_with_end(&["a", "--", "--"], &SPEC).1, Some(1));
        assert_eq!(scan_with_end(&["a"], &SPEC).1, None);
    }

    /// Each item names the argument it starts in; a value taken from the next
    /// argument belongs to its option's.
    #[test]
    fn reports_which_argument_each_item_came_from() {
        let got: Vec<_> = scan_with_origins(&["-qv", "-n", "5", "a", "--color=x", "-qn6"], &SPEC).into_iter().map(Result::unwrap).collect();
        assert_eq!(
            got,
            [
                (0, Short('q', None)),
                (0, Short('v', None)),
                (1, Short('n', Some("5".into()))),
                (3, Operand("a".into())),
                (4, Long("color", Some("x".into()))),
                (5, Short('q', None)),
                (5, Short('n', Some("6".into()))),
            ]
        );
    }

    /// What came before an error is kept, in order, with the error last.
    #[test]
    fn stops_at_the_first_error() {
        assert_eq!(
            scan(&["-q", "f", "-x", "-v"], &SPEC),
            vec![Ok(s('q', None)), Ok(Operand("f".into())), Err("invalid option -- 'x'".to_string())]
        );
    }

    #[test]
    fn errors_name_the_problem() {
        for (args, want) in [
            (&["-n"][..], "option requires an argument -- 'n'"),
            (&["-x"], "invalid option -- 'x'"),
            (&["-qx"], "invalid option -- 'x'"),
            (&["--lines"], "option '--lines' requires an argument"),
            (&["--foo"], "unrecognized option '--foo'"),
            (&["--ver"], "option '--ver' is ambiguous; possibilities: '--verbose' '--version'"),
            (&["--quiet=1"], "option '--quiet' doesn't allow an argument"),
        ] {
            assert_eq!(all(args), Err(want.to_string()), "{args:?}");
        }
    }
}
