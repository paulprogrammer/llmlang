// ------------------------------------------------------------ field schema

#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub(crate) enum FieldType {
    Int,
    Money,
    F64,
    Bool,
    Str,
    Bytes,
    Json,
}

impl FieldType {
    pub(crate) fn from_tag(tag: &str) -> Option<Self> {
        match tag {
            "int" => Some(FieldType::Int),
            "money" => Some(FieldType::Money),
            "f64" => Some(FieldType::F64),
            "bool" => Some(FieldType::Bool),
            "str" => Some(FieldType::Str),
            "bytes" => Some(FieldType::Bytes),
            "json" => Some(FieldType::Json),
            _ => None,
        }
    }

    pub(crate) fn name(self) -> &'static str {
        match self {
            FieldType::Int => "int",
            FieldType::Money => "money",
            FieldType::F64 => "f64",
            FieldType::Bool => "bool",
            FieldType::Str => "str",
            FieldType::Bytes => "bytes",
            FieldType::Json => "json",
        }
    }
}

pub(crate) fn parse_fields(csv: &str) -> Vec<(&str, FieldType)> {
    let mut out = Vec::new();
    for tok in csv.split(',') {
        if tok.is_empty() {
            continue;
        }
        if let Some((n, t)) = tok.split_once(':') {
            if let Some(ty) = FieldType::from_tag(t) {
                out.push((n, ty));
            }
        }
    }
    out
}

/// Money is fixed-point with 4 decimals. Rendered exactly (no double
/// rounding), trailing zeros trimmed to 2 places: `612345 -> "61.2345"`,
/// `1000000 -> "100.00"`, `-50 -> "-0.005"`.
pub(crate) fn money_format(v: i64) -> String {
    let neg = v < 0;
    let a = v.unsigned_abs();
    let frac = format!("{:04}", a % 10_000);
    let bytes = frac.as_bytes();
    let mut keep = 4;
    while keep > 2 && bytes[keep - 1] == b'0' {
        keep -= 1;
    }
    format!(
        "{}{}.{}",
        if neg { "-" } else { "" },
        a / 10_000,
        &frac[..keep]
    )
}

/// `"61.2345"`, `"-12"`, `"0.5"` -> fixed-point units. `None` on bad text or
/// more than 4 decimal places.
pub(crate) fn money_parse(s: &str) -> Option<i64> {
    let b = s.as_bytes();
    let mut i = 0usize;
    let neg = if b.first() == Some(&b'-') {
        i += 1;
        true
    } else {
        false
    };
    if i >= b.len() || !b[i].is_ascii_digit() {
        return None;
    }
    let limit: u64 = if neg {
        (i64::MAX as u64) + 1
    } else {
        i64::MAX as u64
    };
    let mut whole: u64 = 0;
    while i < b.len() && b[i].is_ascii_digit() {
        whole = whole.checked_mul(10)?.checked_add((b[i] - b'0') as u64)?;
        i += 1;
    }
    let mut frac: u64 = 0;
    let mut places = 0usize;
    if i < b.len() && b[i] == b'.' {
        i += 1;
        while i < b.len() && b[i].is_ascii_digit() {
            places += 1;
            if places > 4 {
                return None;
            }
            frac = frac * 10 + (b[i] - b'0') as u64;
            i += 1;
        }
        if places == 0 {
            return None;
        }
    }
    if i != b.len() {
        return None;
    }
    while places < 4 {
        frac *= 10;
        places += 1;
    }
    let mag = whole.checked_mul(10_000)?.checked_add(frac)?;
    if mag > limit {
        return None;
    }
    if neg {
        if mag == (i64::MAX as u64) + 1 {
            Some(i64::MIN)
        } else {
            Some(-(mag as i64))
        }
    } else {
        Some(mag as i64)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn money_format_and_parse_roundtrip() {
        assert_eq!(money_format(612345), "61.2345");
        assert_eq!(money_format(1_000_000), "100.00");
        assert_eq!(money_format(-50), "-0.005");
        assert_eq!(money_format(0), "0.00");

        assert_eq!(money_parse("61.2345"), Some(612345));
        assert_eq!(money_parse("1250.00"), Some(12_500_000));
        assert_eq!(money_parse("-12"), Some(-120_000));
        assert_eq!(money_parse("0.5"), Some(5000));
        // Issue #53: full [i64::MIN, i64::MAX] round-trip
        assert_eq!(money_parse(&money_format(i64::MAX)), Some(i64::MAX));
        assert_eq!(money_parse(&money_format(i64::MIN)), Some(i64::MIN));
        assert_eq!(money_parse("922337203685477.5808"), None);
        assert_eq!(money_parse("-922337203685477.5809"), None);
    }

    #[test]
    fn money_parse_rejects_bad_and_overflow() {
        assert_eq!(money_parse(""), None);
        assert_eq!(money_parse("-"), None);
        assert_eq!(money_parse(".5"), None);
        assert_eq!(money_parse("1.23456"), None);
        assert_eq!(money_parse("1."), None);
        assert_eq!(money_parse("twelve"), None);
        assert_eq!(money_parse("999999999999999999"), None);
    }

    #[test]
    fn parse_fields_typed() {
        let f = parse_fields("vendor:str,cents:money,qty:int,ok:bool,fx:f64,raw:bytes,meta:json,ignored");
        assert_eq!(
            f,
            vec![
                ("vendor", FieldType::Str),
                ("cents", FieldType::Money),
                ("qty", FieldType::Int),
                ("ok", FieldType::Bool),
                ("fx", FieldType::F64),
                ("raw", FieldType::Bytes),
                ("meta", FieldType::Json),
            ]
        );
    }
}
