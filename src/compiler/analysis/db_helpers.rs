//! `db insert`, `db get` and `jn` (SPEC-db-helpers.md): the parts decided
//! at compile time. SQL text is built only from a validated table name and
//! shape field names; values always bind as parameters.

/// `invoices` or `ap.invoices`: letters, digits and `_`, not starting with a
/// digit, at most one dot.
pub fn valid_table(name: &str) -> bool {
    let parts: Vec<&str> = name.split('.').collect();
    parts.len() <= 2
        && parts.iter().all(|p| {
            let mut c = p.chars();
            matches!(c.next(), Some(ch) if ch.is_ascii_alphabetic() || ch == '_')
                && c.all(|ch| ch.is_ascii_alphanumeric() || ch == '_')
        })
}

/// `INSERT INTO t (a, b) VALUES (?1, ?2)`.
pub fn insert_sql(table: &str, fields: &[String]) -> String {
    let marks: Vec<String> = (1..=fields.len()).map(|i| format!("?{}", i)).collect();
    format!("INSERT INTO {} ({}) VALUES ({})", table, fields.join(", "), marks.join(", "))
}

/// `SELECT a, b FROM t WHERE k1 = ?1 AND k2 = ?2`.
pub fn get_sql(table: &str, out_fields: &[String], key_fields: &[String]) -> String {
    let cond: Vec<String> = key_fields.iter().enumerate().map(|(i, k)| format!("{} = ?{}", k, i + 1)).collect();
    let mut sql = format!("SELECT {} FROM {}", out_fields.join(", "), table);
    if !cond.is_empty() {
        sql.push_str(" WHERE ");
        sql.push_str(&cond.join(" AND "));
    }
    sql
}

/// Where each output column of a join comes from.
#[derive(Debug, PartialEq)]
pub struct JoinPlan {
    pub left_key: usize,
    pub right_key: usize,
    /// (side, column): side 0 = left, 1 = right.
    pub columns: Vec<(u8, usize)>,
}

impl JoinPlan {
    /// "L0,R2,L1": the form the runtime reads.
    pub fn encode(&self) -> String {
        self.columns
            .iter()
            .map(|(side, col)| format!("{}{}", if *side == 0 { 'L' } else { 'R' }, col))
            .collect::<Vec<_>>()
            .join(",")
    }
}

/// Plans `jn left right "key" "Out"` (or `"lkey=rkey"`).
pub fn join_plan(left: &[String], right: &[String], key: &str, out: &[String]) -> Result<JoinPlan, String> {
    let (lk, rk) = match key.split_once('=') {
        Some((a, b)) => (a.trim(), b.trim()),
        None => (key.trim(), key.trim()),
    };
    let left_key = left
        .iter()
        .position(|f| f == lk)
        .ok_or_else(|| format!("jn key '{}' is not a field of the left input (fields: {})", lk, left.join(" ")))?;
    let right_key = right
        .iter()
        .position(|f| f == rk)
        .ok_or_else(|| format!("jn key '{}' is not a field of the right input (fields: {})", rk, right.join(" ")))?;
    let mut columns = Vec::with_capacity(out.len());
    for f in out {
        if let Some(i) = left.iter().position(|x| x == f) {
            columns.push((0, i));
        } else if let Some(i) = right.iter().position(|x| x == f) {
            columns.push((1, i));
        } else {
            return Err(format!("jn output field '{}' is on neither input", f));
        }
    }
    Ok(JoinPlan { left_key, right_key, columns })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn f(n: &[&str]) -> Vec<String> {
        n.iter().map(|s| s.to_string()).collect()
    }

    #[test]
    fn table_names() {
        for ok in ["invoices", "ap.invoices", "_tmp", "po_lines2"] {
            assert!(valid_table(ok), "{}", ok);
        }
        for bad in ["", "2fast", "a.b.c", "inv oices", "inv;DROP", "\"Invoices\"", "a.", ".a"] {
            assert!(!valid_table(bad), "{}", bad);
        }
    }

    #[test]
    fn generated_sql() {
        assert_eq!(
            insert_sql("ap.invoices", &f(&["number", "vendor_id", "cents"])),
            "INSERT INTO ap.invoices (number, vendor_id, cents) VALUES (?1, ?2, ?3)"
        );
        assert_eq!(
            get_sql("po_lines", &f(&["sku", "qty"]), &f(&["po", "line_no"])),
            "SELECT sku, qty FROM po_lines WHERE po = ?1 AND line_no = ?2"
        );
        assert_eq!(get_sql("t", &f(&["a"]), &[]), "SELECT a FROM t");
    }

    #[test]
    fn join_plans() {
        let p = join_plan(&f(&["sku", "qty"]), &f(&["unit", "sku"]), "sku", &f(&["sku", "qty", "unit"])).unwrap();
        assert_eq!((p.left_key, p.right_key), (0, 1));
        assert_eq!(p.encode(), "L0,L1,R0");
        let p = join_plan(&f(&["vendor_id", "cents"]), &f(&["id", "name"]), "vendor_id=id", &f(&["name", "cents"])).unwrap();
        assert_eq!((p.left_key, p.right_key, p.encode()), (0, 0, "R1,L1".to_string()));
        assert!(join_plan(&f(&["a"]), &f(&["b"]), "a", &f(&["a"])).unwrap_err().contains("right input"));
        assert!(join_plan(&f(&["a"]), &f(&["a"]), "a", &f(&["a", "z"])).unwrap_err().contains("'z'"));
    }
}
