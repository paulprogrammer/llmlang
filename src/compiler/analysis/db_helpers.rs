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

use crate::compiler::ast::FieldType;

/// Where each output column of a join comes from.
#[derive(Debug, PartialEq)]
pub struct JoinPlan {
    pub left_key: usize,
    pub right_key: usize,
    pub key_is_text: bool,
    /// (side, column, is_ptr): side 0 = left, 1 = right; is_ptr = Str or Bytes.
    pub columns: Vec<(u8, usize, bool)>,
}

impl JoinPlan {
    /// `"K:s;L0:p,L1:s,R0:s"` (key kind `s`/`i`, then side/col/ptr`:p` or `:s`).
    pub fn encode(&self) -> String {
        let key_kind = if self.key_is_text { 's' } else { 'i' };
        let cols = self
            .columns
            .iter()
            .map(|(side, col, is_ptr)| {
                format!(
                    "{}{}:{}",
                    if *side == 0 { 'L' } else { 'R' },
                    col,
                    if *is_ptr { 'p' } else { 's' }
                )
            })
            .collect::<Vec<_>>()
            .join(",");
        format!("K:{};{}", key_kind, cols)
    }
}

fn is_text_or_bytes(ty: FieldType) -> bool {
    matches!(ty, FieldType::Str | FieldType::Bytes | FieldType::Json)
}

/// Plans `jn left right "key" "Out"` (or `"lkey=rkey"`).
pub fn join_plan(
    left: &[String],
    left_types: &[FieldType],
    right: &[String],
    right_types: &[FieldType],
    key: &str,
    out: &[String],
    out_types: &[FieldType],
) -> Result<JoinPlan, String> {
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
    let l_ty = left_types.get(left_key).copied().unwrap_or(FieldType::Int);
    let r_ty = right_types.get(right_key).copied().unwrap_or(FieldType::Int);
    let l_text = is_text_or_bytes(l_ty);
    let r_text = is_text_or_bytes(r_ty);
    if l_text != r_text
        || (l_ty == FieldType::F64) != (r_ty == FieldType::F64)
        || (l_ty == FieldType::Bytes) != (r_ty == FieldType::Bytes)
    {
        return Err(format!(
            "jn key '{}' has incompatible types across inputs ({} vs {})",
            key,
            l_ty.name(),
            r_ty.name()
        ));
    }
    let mut columns = Vec::with_capacity(out.len());
    for (out_idx, f) in out.iter().enumerate() {
        let out_ty = out_types.get(out_idx).copied().unwrap_or(FieldType::Int);
        if let Some(i) = left.iter().position(|x| x == f) {
            let src_ty = left_types.get(i).copied().unwrap_or(FieldType::Int);
            if !out_ty.accepts(src_ty) {
                return Err(format!(
                    "jn output field '{}' is {}; left input provides {}",
                    f,
                    out_ty.name(),
                    src_ty.name()
                ));
            }
            columns.push((0, i, is_text_or_bytes(src_ty)));
        } else if let Some(i) = right.iter().position(|x| x == f) {
            let src_ty = right_types.get(i).copied().unwrap_or(FieldType::Int);
            if !out_ty.accepts(src_ty) {
                return Err(format!(
                    "jn output field '{}' is {}; right input provides {}",
                    f,
                    out_ty.name(),
                    src_ty.name()
                ));
            }
            columns.push((1, i, is_text_or_bytes(src_ty)));
        } else {
            return Err(format!("jn output field '{}' is on neither input", f));
        }
    }
    Ok(JoinPlan {
        left_key,
        right_key,
        key_is_text: l_text,
        columns,
    })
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
        use FieldType::*;
        let p = join_plan(
            &f(&["sku", "qty"]),
            &[Str, Int],
            &f(&["unit", "sku"]),
            &[Money, Str],
            "sku",
            &f(&["sku", "qty", "unit"]),
            &[Str, Int, Money],
        )
        .unwrap();
        assert_eq!((p.left_key, p.right_key, p.key_is_text), (0, 1, true));
        assert_eq!(p.encode(), "K:s;L0:p,L1:s,R0:s");
        let p = join_plan(
            &f(&["vendor_id", "cents"]),
            &[Int, Money],
            &f(&["id", "name"]),
            &[Int, Str],
            "vendor_id=id",
            &f(&["name", "cents"]),
            &[Str, Money],
        )
        .unwrap();
        assert_eq!((p.left_key, p.right_key, p.encode()), (0, 0, "K:i;R1:p,L1:s".to_string()));
        assert!(join_plan(&f(&["a"]), &[Int], &f(&["b"]), &[Int], "a", &f(&["a"]), &[Int]).unwrap_err().contains("right input"));
        assert!(join_plan(&f(&["a"]), &[Int], &f(&["a"]), &[Int], "a", &f(&["a", "z"]), &[Int, Int]).unwrap_err().contains("'z'"));
        assert!(join_plan(&f(&["a", "v"]), &[Int, Int], &f(&["a"]), &[Int], "a", &f(&["a", "v"]), &[Int, Str]).unwrap_err().contains("left input provides int"));
    }
}
