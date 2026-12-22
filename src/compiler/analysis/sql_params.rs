//! Named query parameters: `:name` placeholders in a literal SQL string,
//! resolved at compile time against the fields of the parameter shape.
//!
//! `SELECT ... WHERE vendor = :vendor AND cents > :min_cents` with params of
//! shape `# Filter min_cents vendor` becomes `... vendor = ?2 AND cents > ?1`:
//! numbered placeholders keyed by field position, so a name may appear more
//! than once and in any order. SQLite takes `?N` natively; the pg and duckdb
//! drivers translate it to `$N`.
//!
//! Placeholders are only recognized outside string literals, quoted
//! identifiers, comments and dollar quotes. `::` (a Postgres cast) and `:`
//! followed by a digit (an array slice) are not placeholders.

/// What a SQL string uses for parameters.
#[derive(Debug, PartialEq)]
pub struct Scan {
    /// `:name` placeholders in order of appearance, with their byte ranges.
    pub named: Vec<(String, usize, usize)>,
    /// Whether a positional `?` (or `?N`) appears.
    pub positional: bool,
}

pub fn scan(sql: &str) -> Scan {
    let b = sql.as_bytes();
    let n = b.len();
    let mut named = Vec::new();
    let mut positional = false;
    let mut i = 0;
    let is_ident_start = |c: u8| c.is_ascii_alphabetic() || c == b'_';
    let is_ident = |c: u8| c.is_ascii_alphanumeric() || c == b'_';
    while i < n {
        let c = b[i];
        if (c == b'E' || c == b'e')
            && i + 1 < n
            && b[i + 1] == b'\''
            && (i == 0 || !is_ident(b[i - 1]))
        {
            i += 2;
            while i < n {
                if b[i] == b'\\' && i + 1 < n {
                    i += 2;
                } else if b[i] == b'\'' {
                    if i + 1 < n && b[i + 1] == b'\'' {
                        i += 2;
                    } else {
                        i += 1;
                        break;
                    }
                } else {
                    i += 1;
                }
            }
        } else if c == b'\'' || c == b'"' {
            // Quoted: a doubled quote is an escaped quote.
            i += 1;
            while i < n {
                if b[i] == c {
                    if i + 1 < n && b[i + 1] == c {
                        i += 2;
                        continue;
                    }
                    break;
                }
                i += 1;
            }
            i += 1;
        } else if c == b'-' && i + 1 < n && b[i + 1] == b'-' {
            while i < n && b[i] != b'\n' {
                i += 1;
            }
        } else if c == b'/' && i + 1 < n && b[i + 1] == b'*' {
            i += 2;
            let mut depth = 1usize;
            while i + 1 < n && depth > 0 {
                if b[i] == b'/' && b[i + 1] == b'*' {
                    depth += 1;
                    i += 2;
                } else if b[i] == b'*' && b[i + 1] == b'/' {
                    depth -= 1;
                    i += 2;
                } else {
                    i += 1;
                }
            }
            if depth > 0 {
                i = n;
            }
        } else if c == b'$' {
            // Dollar quote $tag$ ... $tag$ (a $1 parameter is left alone).
            let mut t = i + 1;
            while t < n && is_ident(b[t]) && !b[i + 1].is_ascii_digit() {
                t += 1;
            }
            if t < n && b[t] == b'$' && !(i + 1 < n && b[i + 1].is_ascii_digit()) {
                let tag = &sql[i..=t];
                match sql[t + 1..].find(tag) {
                    Some(off) => i = t + 1 + off + tag.len(),
                    None => i = n,
                }
            } else {
                i += 1;
            }
        } else if c == b'?' {
            positional = true;
            i += 1;
        } else if c == b':' && i + 1 < n && is_ident_start(b[i + 1]) && (i == 0 || b[i - 1] != b':') {
            let start = i;
            i += 1;
            while i < n && is_ident(b[i]) {
                i += 1;
            }
            named.push((sql[start + 1..i].to_string(), start, i));
        } else {
            i += 1;
        }
    }
    Scan { named, positional }
}

/// Rewrites `:name` placeholders to `?N` (N = the field's 1-based position
/// in `fields`). Ok(None) when the SQL has no named placeholders.
pub fn rewrite(sql: &str, shape: &str, fields: &[String]) -> Result<Option<String>, String> {
    let s = scan(sql);
    if s.named.is_empty() {
        return Ok(None);
    }
    if s.positional {
        return Err("the SQL mixes ? and :name placeholders; use one style".to_string());
    }
    let mut out = String::with_capacity(sql.len());
    let mut last = 0;
    for (name, start, end) in &s.named {
        let pos = fields.iter().position(|f| f == name).ok_or_else(|| {
            format!("query parameter :{} is not a field of shape '{}' (fields: {})", name, shape, fields.join(" "))
        })?;
        out.push_str(&sql[last..*start]);
        out.push_str(&format!("?{}", pos + 1));
        last = *end;
    }
    out.push_str(&sql[last..]);
    Ok(Some(out))
}

/// Rewrites with the params shape when it is known; otherwise from every
/// shape that has all the named fields, provided they agree on the
/// positions (the same rule `G` follows for values of unknown shape).
pub fn resolve<'a>(
    sql: &str,
    known: Option<(&str, &[String])>,
    all: impl Iterator<Item = (&'a String, &'a Vec<String>)>,
) -> Result<Option<String>, String> {
    if let Some((shape, fields)) = known {
        return rewrite(sql, shape, fields);
    }
    let s = scan(sql);
    if s.named.is_empty() {
        return Ok(None);
    }
    let mut candidates: Vec<(String, String)> = Vec::new();
    for (shape, fields) in all {
        if s.named.iter().all(|(n, _, _)| fields.contains(n)) {
            if let Ok(Some(out)) = rewrite(sql, shape, fields) {
                candidates.push((shape.clone(), out));
            } else if s.positional {
                return rewrite(sql, shape, fields);
            }
        }
    }
    candidates.sort();
    match candidates.first() {
        None => {
            let names: Vec<String> = s.named.iter().map(|(n, _, _)| format!(":{}", n)).collect();
            Err(format!("no shape has all of the fields {} named in the SQL", names.join(" ")))
        }
        Some((_, first)) if candidates.iter().all(|(_, o)| o == first) => Ok(Some(first.clone())),
        Some(_) => {
            let list: Vec<&str> = candidates.iter().map(|(s, _)| s.as_str()).collect();
            Err(format!(
                "the params value's shape is unknown here and the named fields sit at different positions in {}; bind it from N or a function returning one of them",
                list.join(", ")
            ))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn f(names: &[&str]) -> Vec<String> {
        names.iter().map(|s| s.to_string()).collect()
    }

    #[test]
    fn rewrites_by_field_position_in_any_order_and_repeated() {
        let fields = f(&["min_cents", "vendor"]);
        let sql = "SELECT number FROM bills WHERE vendor = :vendor AND cents >= :min_cents OR payee = :vendor";
        assert_eq!(
            rewrite(sql, "Filter", &fields).unwrap().unwrap(),
            "SELECT number FROM bills WHERE vendor = ?2 AND cents >= ?1 OR payee = ?2"
        );
    }

    #[test]
    fn leaves_positional_and_plain_sql_alone() {
        let fields = f(&["a"]);
        assert_eq!(rewrite("SELECT 1 WHERE x = ?", "P", &fields).unwrap(), None);
        assert_eq!(rewrite("SELECT 1", "P", &fields).unwrap(), None);
    }

    #[test]
    fn ignores_casts_slices_quotes_and_comments() {
        let fields = f(&["id"]);
        let sql = "SELECT amount::text, tags[1:2], ':nope', \":also\" -- :comment\n /* :block */ FROM t WHERE id = :id AND body = $q$ :dollar $q$ AND p = $1";
        let out = rewrite(sql, "P", &fields).unwrap().unwrap();
        assert!(out.contains("WHERE id = ?1"), "{}", out);
        for kept in ["amount::text", "tags[1:2]", "':nope'", "\":also\"", "-- :comment", "/* :block */", "$q$ :dollar $q$", "$1"] {
            assert!(out.contains(kept), "{} missing from {}", kept, out);
        }
        assert_eq!(scan("SELECT 'it''s :x' WHERE a = :a").named.len(), 1);

        let esc = "SELECT E'it\\'s :nope', /* outer /* :inner */ :also */ :id FROM t";
        assert_eq!(
            rewrite(esc, "P", &fields).unwrap().unwrap(),
            "SELECT E'it\\'s :nope', /* outer /* :inner */ :also */ ?1 FROM t"
        );
    }

    #[test]
    fn resolves_unknown_shape_when_positions_agree() {
        use std::collections::HashMap;
        let mut shapes: HashMap<String, Vec<String>> = HashMap::new();
        shapes.insert("PayReq".into(), f(&["vendor", "cents", "ref"]));
        shapes.insert("Refund".into(), f(&["vendor", "cents", "reason"]));
        shapes.insert("Other".into(), f(&["x"]));
        let sql = "UPDATE t SET cents = :cents WHERE vendor = :vendor";
        assert_eq!(resolve(sql, None, shapes.iter()).unwrap().unwrap(), "UPDATE t SET cents = ?2 WHERE vendor = ?1");
        shapes.insert("Swapped".into(), f(&["cents", "vendor"]));
        let e = resolve(sql, None, shapes.iter()).unwrap_err();
        assert!(e.contains("PayReq") && e.contains("Swapped"), "{}", e);
        let e = resolve("SELECT :nobody", None, shapes.iter()).unwrap_err();
        assert!(e.contains(":nobody"), "{}", e);
    }

    #[test]
    fn rejects_unknown_names_and_mixed_styles() {
        let fields = f(&["vendor", "min_cents"]);
        let e = rewrite("SELECT 1 WHERE vendor = :vendr", "Filter", &fields).unwrap_err();
        assert!(e.contains(":vendr") && e.contains("Filter") && e.contains("vendor min_cents"), "{}", e);
        let e = rewrite("SELECT 1 WHERE vendor = :vendor AND cents > ?", "Filter", &fields).unwrap_err();
        assert!(e.contains("mixes"), "{}", e);
    }
}
