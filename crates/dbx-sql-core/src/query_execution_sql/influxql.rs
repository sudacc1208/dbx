//! InfluxQL has its own identifier, string and regex rules. Only prove a
//! single read here. The driver can also execute Flux, which is not SQL.

#[derive(Debug, PartialEq)]
pub enum ReadScope<'a> {
    Server,
    Databases(Vec<&'a str>),
}

/// Return the explicit database references of a single InfluxQL read.
/// Unrecognized or ambiguous input is not proof of a read.
pub fn read_scope(sql: &str) -> Option<ReadScope<'_>> {
    // Match the driver's routing decision even for a pipe in a literal.
    if sql.contains("|>") || sql.contains('\0') {
        return None;
    }
    let mut rest = skip_trivia(sql)?;
    let verb = next_token(&mut rest, false)?;
    let show = verb.eq_ignore_ascii_case("SHOW");
    if rest.is_empty() || rest.starts_with(';') || (!show && !verb.eq_ignore_ascii_case("SELECT")) {
        return None;
    }

    let mut databases = Vec::new();
    let mut server_wide = false;
    let mut previous = ["", "", verb];
    while !rest.is_empty() {
        let [first, separator, last] = previous;
        // A slash after a value is division. Only skip a regex where a
        // field, measurement or pattern can begin.
        let regex_position = matches!(last, "~" | "(" | ",")
            || (last == "." && database_name(separator).is_some())
            || ["SELECT", "FROM", "BY"].iter().any(|word| last.eq_ignore_ascii_case(word));
        let token = next_token(&mut rest, regex_position)?;
        if token == ";" && rest.is_empty() {
            break;
        }
        if token == ";" || token.eq_ignore_ascii_case("INTO") {
            return None;
        }
        if show && separator.is_empty() {
            // Other SHOW forms (e.g. SHARDS or DIAGNOSTICS) describe the
            // server. MCP handles SHOW DATABASES separately with scoped output.
            server_wide = !["MEASUREMENTS", "MEASUREMENT", "SERIES", "FIELD", "TAG", "RETENTION"]
                .iter()
                .any(|kind| token.eq_ignore_ascii_case(kind));
        }
        if show && last.eq_ignore_ascii_case("ON") {
            databases.push(database_name(token)?);
        }
        // rp.measurement is local. Only db.rp.measurement names a
        // database. Refuse an omitted retention policy rather than losing
        // the database when a generic SQL parser collapses empty parts.
        if token == "." {
            if last == "." {
                return None;
            }
            if separator == "." {
                databases.push(database_name(first)?);
            }
        }
        previous = [separator, last, token];
    }
    Some(if server_wide { ReadScope::Server } else { ReadScope::Databases(databases) })
}

fn database_name(token: &str) -> Option<&str> {
    if let Some(quoted) = token.strip_prefix('"').and_then(|s| s.strip_suffix('"')) {
        return (!quoted.is_empty() && !quoted.contains('\\')).then_some(quoted);
    }
    token.starts_with(|c: char| c.is_ascii_alphabetic() || c == '_').then_some(token)
}

// Skip comments only between tokens. Comment markers inside a regex or
// quoted value belong to that token, and a block comment must be closed.
fn skip_trivia(mut source: &str) -> Option<&str> {
    loop {
        source = source.trim_start();
        if let Some(line) = source.strip_prefix("--") {
            source = line.split_once(['\r', '\n']).map_or("", |(_, tail)| tail);
        } else if let Some(block) = source.strip_prefix("/*") {
            source = block.split_once("*/")?.1;
        } else {
            return Some(source);
        }
    }
}

fn next_token<'a>(rest: &mut &'a str, regex_position: bool) -> Option<&'a str> {
    let source = *rest;
    let mut chars = source.char_indices();
    let (_, first) = chars.next()?;
    let end = if matches!(first, '\'' | '"') || first == '/' && regex_position {
        loop {
            let (idx, ch) = chars.next()?;
            if matches!(ch, '\r' | '\n') {
                return None;
            }
            if ch == first {
                break idx + 1;
            }
            if ch == '\\' {
                // InfluxQL ScanRegex only consumes an escaped slash. Other
                // characters, including another backslash, are read again.
                if first == '/' {
                    if chars.as_str().starts_with('/') {
                        chars.next()?;
                    }
                } else if !matches!(chars.next()?.1, 'n' | '\\' | '"' | '\'') {
                    return None;
                }
            }
        }
    } else if first.is_ascii_alphabetic() || first == '_' {
        let end = source.find(|c: char| !c.is_ascii_alphanumeric() && c != '_').unwrap_or(source.len());
        // The upstream scanner folds an adjacent quoted name into the
        // identifier. Do not use just its bare prefix for scope checks.
        if source[end..].starts_with('"') {
            return None;
        }
        end
    } else if first.is_ascii_digit() {
        // A number ends before a following keyword, even without whitespace.
        source.find(|c: char| !c.is_ascii_digit()).unwrap_or(source.len())
    } else {
        first.len_utf8()
    };
    *rest = skip_trivia(&source[end..])?;
    Some(&source[..end])
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn distinguishes_retention_policies_from_explicit_database_names() {
        for (sql, names) in [
            (r#"SELECT * FROM "autogen"."cpu" WHERE "on" = 'into;'"#, vec![]),
            (r#"SELECT * FROM "prod.eu".rp./cpu.*/, other.rp.mem"#, vec!["prod.eu", "other"]),
            (r#"SHOW TAG VALUES ON "Metrics" WITH KEY =~ /on\/into/"#, vec!["Metrics"]),
        ] {
            assert_eq!(read_scope(sql), Some(ReadScope::Databases(names)), "{sql}");
        }
        for sql in ["SHOW SHARDS", "SHOW CONTINUOUS QUERIES", "SHOW DIAGNOSTICS"] {
            assert_eq!(read_scope(sql), Some(ReadScope::Server), "{sql}");
        }
    }

    #[test]
    fn rejects_ambiguous_or_unterminated_input() {
        for sql in [
            "SELECT /unfinished FROM cpu",
            "SELECT * FROM cpu WHERE host =~ /unfinished",
            r#"SELECT * FROM "unfinished"#,
            "SELECT * FROM cpu;;",
            "SHOW MEASUREMENTS ON *",
            "SELECT * FROM other..cpu",
            "SELECT * FROM cpu /* unfinished",
            "SELECT * FROM cpu; -- latest\nDROP MEASUREMENT cpu",
            r#"SHOW MEASUREMENTS ON metrics"other""#,
        ] {
            assert_eq!(read_scope(sql), None, "{sql}");
        }
    }
}
