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
    if sql.contains("|>") {
        return None;
    }
    let source = sql.trim();
    let mut rest = source.strip_suffix(';').unwrap_or(source).trim_end();
    let verb = next_token(&mut rest, false)?;
    let show = verb.eq_ignore_ascii_case("SHOW");
    if rest.is_empty() || (!show && !verb.eq_ignore_ascii_case("SELECT")) {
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
    token.starts_with(|c: char| c.is_alphabetic() || c == '_').then_some(token)
}

fn next_token<'a>(rest: &mut &'a str, regex_position: bool) -> Option<&'a str> {
    let source = *rest;
    let mut chars = source.char_indices();
    let (_, first) = chars.next()?;
    if source.starts_with("--") || source.starts_with("/*") {
        return None;
    }
    let end = if matches!(first, '\'' | '"') || first == '/' && regex_position {
        loop {
            let (idx, ch) = chars.next()?;
            if ch == first {
                break idx + 1;
            }
            if ch == '\\' {
                chars.next()?;
            }
        }
    } else if first.is_alphabetic() || first == '_' {
        source.find(|c: char| !c.is_alphanumeric() && c != '_').unwrap_or(source.len())
    } else if first.is_ascii_digit() {
        // A number ends before a following keyword, even without whitespace.
        source.find(|c: char| !c.is_ascii_digit()).unwrap_or(source.len())
    } else {
        first.len_utf8()
    };
    *rest = source[end..].trim_start();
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
            "SELECT * FROM cpu /* comment */",
        ] {
            assert_eq!(read_scope(sql), None, "{sql}");
        }
    }
}
