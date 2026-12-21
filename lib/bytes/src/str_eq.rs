//! String equality and Unicode case / diacritic folding (`I str ...`).
//!
//! Option flags (bitmask):
//! - `0`: exact UTF-8 equality
//! - `1`: case-insensitive (`STR_EQ_CASE`)
//! - `2`: flatten diacritics / accents while preserving case (`STR_EQ_DIACRITICS`)
//! - `3`: case-insensitive + diacritic flattening (`STR_EQ_CASE | STR_EQ_DIACRITICS`)

use llm_rt_sys as rt;

pub const STR_EQ_CASE: i64 = 1;
pub const STR_EQ_DIACRITICS: i64 = 2;

#[inline]
fn is_combining_diacritic(c: char) -> bool {
    let u = c as u32;
    matches!(
        u,
        0x0300..=0x036F
            | 0x1AB0..=0x1AFF
            | 0x1DC0..=0x1DFF
            | 0x20D0..=0x20FF
            | 0xFE20..=0xFE2F
    )
}

/// Maps common precomposed Latin characters (Latin-1 Supplement, Latin
/// Extended-A/B, and Latin Extended Additional / Vietnamese) to their unaccented
/// ASCII base letter(s), preserving case.
fn strip_precomposed_latin(c: char) -> Option<&'static str> {
    let s = match c {
        // Latin-1 Supplement (0x00C0..=0x00FF)
        'À' | 'Á' | 'Â' | 'Ã' | 'Ä' | 'Å' => "A",
        'à' | 'á' | 'â' | 'ã' | 'ä' | 'å' => "a",
        'Æ' => "AE",
        'æ' => "ae",
        'Ç' => "C",
        'ç' => "c",
        'È' | 'É' | 'Ê' | 'Ë' => "E",
        'è' | 'é' | 'ê' | 'ë' => "e",
        'Ì' | 'Í' | 'Î' | 'Ï' => "I",
        'ì' | 'í' | 'î' | 'ï' => "i",
        'Ð' => "D",
        'ð' => "d",
        'Ñ' => "N",
        'ñ' => "n",
        'Ò' | 'Ó' | 'Ô' | 'Õ' | 'Ö' | 'Ø' => "O",
        'ò' | 'ó' | 'ô' | 'õ' | 'ö' | 'ø' => "o",
        'Ù' | 'Ú' | 'Û' | 'Ü' => "U",
        'ù' | 'ú' | 'û' | 'ü' => "u",
        'Ý' | 'Ÿ' => "Y",
        'ý' | 'ÿ' => "y",
        'Þ' => "TH",
        'þ' => "th",
        'ß' => "ss",
        'ẞ' => "SS",

        // Latin Extended-A (0x0100..=0x017F)
        'Ā' | 'Ă' | 'Ą' => "A",
        'ā' | 'ă' | 'ą' => "a",
        'Ć' | 'Ĉ' | 'Ċ' | 'Č' => "C",
        'ć' | 'ĉ' | 'ċ' | 'č' => "c",
        'Ď' | 'Đ' => "D",
        'ď' | 'đ' => "d",
        'Ē' | 'Ĕ' | 'Ė' | 'Ę' | 'Ě' => "E",
        'ē' | 'ĕ' | 'ė' | 'ę' | 'ě' => "e",
        'Ĝ' | 'Ğ' | 'Ġ' | 'Ģ' => "G",
        'ĝ' | 'ğ' | 'ġ' | 'ģ' => "g",
        'Ĥ' | 'Ħ' => "H",
        'ĥ' | 'ħ' => "h",
        'Ĩ' | 'Ī' | 'Ĭ' | 'Į' | 'İ' => "I",
        'ĩ' | 'ī' | 'ĭ' | 'į' | 'ı' => "i",
        'Ĳ' => "IJ",
        'ĳ' => "ij",
        'Ĵ' => "J",
        'ĵ' => "j",
        'Ķ' => "K",
        'ķ' | 'ĸ' => "k",
        'Ĺ' | 'Ļ' | 'Ľ' | 'Ŀ' | 'Ł' => "L",
        'ĺ' | 'ļ' | 'ľ' | 'ŀ' | 'ł' => "l",
        'Ń' | 'Ņ' | 'Ň' | 'Ŋ' => "N",
        'ń' | 'ņ' | 'ň' | 'ŉ' | 'ŋ' => "n",
        'Ō' | 'Ŏ' | 'Ő' => "O",
        'ō' | 'ŏ' | 'ő' => "o",
        'Œ' => "OE",
        'œ' => "oe",
        'Ŕ' | 'Ŗ' | 'Ř' => "R",
        'ŕ' | 'ŗ' | 'ř' => "r",
        'Ś' | 'Ŝ' | 'Ş' | 'Š' => "S",
        'ś' | 'ŝ' | 'ş' | 'š' | 'ſ' => "s",
        'Ţ' | 'Ť' | 'Ŧ' => "T",
        'ţ' | 'ť' | 'ŧ' => "t",
        'Ũ' | 'Ū' | 'Ŭ' | 'Ů' | 'Ű' | 'Ų' => "U",
        'ũ' | 'ū' | 'ŭ' | 'ů' | 'ű' | 'ų' => "u",
        'Ŵ' => "W",
        'ŵ' => "w",
        'Ŷ' => "Y",
        'ŷ' => "y",
        'Ź' | 'Ż' | 'Ž' => "Z",
        'ź' | 'ż' | 'ž' => "z",

        // Common Latin Extended-B (0x0180..=0x024F)
        'Ơ' | 'Ǒ' | 'Ǫ' | 'Ǭ' | 'Ǿ' | 'Ȍ' | 'Ȏ' | 'Ȫ' | 'Ȭ' | 'Ȯ' | 'Ȱ' => "O",
        'ơ' | 'ǒ' | 'ǫ' | 'ǭ' | 'ǿ' | 'ȍ' | 'ȏ' | 'ȫ' | 'ȭ' | 'ȯ' | 'ȱ' => "o",
        'Ư' | 'Ǔ' | 'Ǖ' | 'Ǘ' | 'Ǚ' | 'Ǜ' | 'Ȕ' | 'Ȗ' => "U",
        'ư' | 'ǔ' | 'ǖ' | 'ǘ' | 'ǚ' | 'ǜ' | 'ȕ' | 'ȗ' => "u",
        'Ǎ' | 'Ǟ' | 'Ǡ' | 'Ǻ' | 'Ȁ' | 'Ȃ' | 'Ȧ' => "A",
        'ǎ' | 'ǟ' | 'ǡ' | 'ǻ' | 'ȁ' | 'ȃ' | 'ȧ' => "a",
        'Ǣ' | 'Ǽ' => "AE",
        'ǣ' | 'ǽ' => "ae",
        'Ǧ' | 'Ǥ' => "G",
        'ǧ' | 'ǥ' => "g",
        'Ǩ' => "K",
        'ǩ' => "k",
        'Ǐ' | 'Ȉ' | 'Ȋ' => "I",
        'ǐ' | 'ȉ' | 'ȋ' => "i",
        'ǰ' => "j",
        'Ǳ' | 'Ǆ' => "DZ",
        'ǲ' | 'ǅ' => "Dz",
        'ǳ' | 'ǆ' => "dz",
        'Ǉ' => "LJ",
        'ǈ' => "Lj",
        'ǉ' => "lj",
        'Ǌ' => "NJ",
        'ǋ' => "Nj",
        'ǌ' => "nj",
        'Ȅ' | 'Ȇ' | 'Ȩ' => "E",
        'ȅ' | 'ȇ' | 'ȩ' => "e",
        'Ȑ' | 'Ȓ' => "R",
        'ȑ' | 'ȓ' => "r",
        'Ș' => "S",
        'ș' => "s",
        'Ț' => "T",
        'ț' => "t",
        'Ȟ' => "H",
        'ȟ' => "h",
        'Ȳ' => "Y",
        'ȳ' => "y",

        // Latin Extended Additional (0x1E00..=0x1EFF, incl. Vietnamese)
        'Ạ' | 'Ả' | 'Ấ' | 'Ầ' | 'Ẩ' | 'Ẫ' | 'Ậ' | 'Ắ' | 'Ằ' | 'Ẳ' | 'Ẵ' | 'Ặ' | 'Ḁ' => "A",
        'ạ' | 'ả' | 'ấ' | 'ầ' | 'ẩ' | 'ẫ' | 'ậ' | 'ắ' | 'ằ' | 'ẳ' | 'ẵ' | 'ặ' | 'ḁ' | 'ẚ' => "a",
        'Ḃ' | 'Ḅ' | 'Ḇ' => "B",
        'ḃ' | 'ḅ' | 'ḇ' => "b",
        'Ḉ' => "C",
        'ḉ' => "c",
        'Ḋ' | 'Ḍ' | 'Ḏ' | 'Ḑ' | 'Ḓ' => "D",
        'ḋ' | 'ḍ' | 'ḏ' | 'ḑ' | 'ḓ' => "d",
        'Ḕ' | 'Ḗ' | 'Ḙ' | 'Ḛ' | 'Ḝ' | 'Ẹ' | 'Ẻ' | 'Ẽ' | 'Ế' | 'Ề' | 'Ể' | 'Ễ' | 'Ệ' => "E",
        'ḕ' | 'ḗ' | 'ḙ' | 'ḛ' | 'ḝ' | 'ẹ' | 'ẻ' | 'ẽ' | 'ế' | 'ề' | 'ể' | 'ễ' | 'ệ' => "e",
        'Ḟ' => "F",
        'ḟ' => "f",
        'Ḡ' => "G",
        'ḡ' => "g",
        'Ḣ' | 'Ḥ' | 'Ḧ' | 'Ḩ' | 'Ḫ' => "H",
        'ḣ' | 'ḥ' | 'ḧ' | 'ḩ' | 'ḫ' | 'ẖ' => "h",
        'Ḭ' | 'Ḯ' | 'Ỉ' | 'Ị' => "I",
        'ḭ' | 'ḯ' | 'ỉ' | 'ị' => "i",
        'Ḱ' | 'Ḳ' | 'Ḵ' => "K",
        'ḱ' | 'ḳ' | 'ḵ' => "k",
        'Ḷ' | 'Ḹ' | 'Ḻ' | 'Ḽ' => "L",
        'ḷ' | 'ḹ' | 'ḻ' | 'ḽ' => "l",
        'Ḿ' | 'Ṁ' | 'Ṃ' => "M",
        'ḿ' | 'ṁ' | 'ṃ' => "m",
        'Ṅ' | 'Ṇ' | 'Ṉ' | 'Ṋ' => "N",
        'ṅ' | 'ṇ' | 'ṉ' | 'ṋ' => "n",
        'Ṍ' | 'Ṏ' | 'Ṑ' | 'Ṓ' | 'Ọ' | 'Ỏ' | 'Ố' | 'Ồ' | 'Ổ' | 'Ỗ' | 'Ộ' | 'Ớ' | 'Ờ' | 'Ở' | 'Ỡ' | 'Ợ' => "O",
        'ṍ' | 'ṏ' | 'ṑ' | 'ṓ' | 'ọ' | 'ỏ' | 'ố' | 'ồ' | 'ổ' | 'ỗ' | 'ộ' | 'ớ' | 'ờ' | 'ở' | 'ỡ' | 'ợ' => "o",
        'Ṕ' | 'Ṗ' => "P",
        'ṕ' | 'ṗ' => "p",
        'Ṙ' | 'Ṛ' | 'Ṝ' | 'Ṟ' => "R",
        'ṙ' | 'ṛ' | 'ṝ' | 'ṟ' => "r",
        'Ṡ' | 'Ṣ' | 'Ṥ' | 'Ṧ' | 'Ṩ' => "S",
        'ṡ' | 'ṣ' | 'ṥ' | 'ṧ' | 'ṩ' => "s",
        'Ṫ' | 'Ṭ' | 'Ṯ' | 'Ṱ' => "T",
        'ṫ' | 'ṭ' | 'ṯ' | 'ṱ' | 'ẗ' => "t",
        'Ṳ' | 'Ṵ' | 'Ṷ' | 'Ṹ' | 'Ṻ' | 'Ụ' | 'Ủ' | 'Ứ' | 'Ừ' | 'Ử' | 'Ữ' | 'Ự' => "U",
        'ṳ' | 'ṵ' | 'ṷ' | 'ṹ' | 'ṻ' | 'ụ' | 'ủ' | 'ứ' | 'ừ' | 'ử' | 'ữ' | 'ự' => "u",
        'Ṽ' | 'Ṿ' => "V",
        'ṽ' | 'ṿ' => "v",
        'Ẁ' | 'Ẃ' | 'Ẅ' | 'Ẇ' | 'Ẉ' => "W",
        'ẁ' | 'ẃ' | 'ẅ' | 'ẇ' | 'ẉ' | 'ẘ' => "w",
        'Ẋ' | 'Ẍ' => "X",
        'ẋ' | 'ẍ' => "x",
        'Ẏ' | 'Ỳ' | 'Ỵ' | 'Ỷ' | 'Ỹ' => "Y",
        'ẏ' | 'ỳ' | 'ỵ' | 'ỷ' | 'ỹ' | 'ẙ' => "y",
        'Ẑ' | 'Ẓ' | 'Ẕ' => "Z",
        'ẑ' | 'ẓ' | 'ẕ' => "z",
        _ => return None,
    };
    Some(s)
}

fn push_case_folded(ch: char, out: &mut String) {
    match ch {
        'ß' | 'ẞ' => out.push_str("ss"),
        'ς' => out.push('σ'),
        other => {
            for lc in other.to_lowercase() {
                out.push(lc);
            }
        }
    }
}

pub fn fold_string(s: &str, flags: i64) -> String {
    let case_fold = (flags & STR_EQ_CASE) != 0;
    let diacritics = (flags & STR_EQ_DIACRITICS) != 0;
    if !case_fold && !diacritics {
        return s.to_string();
    }
    let mut out = String::with_capacity(s.len());
    for ch in s.chars() {
        if diacritics {
            if is_combining_diacritic(ch) {
                continue;
            }
            if let Some(base) = strip_precomposed_latin(ch) {
                if case_fold {
                    for bc in base.chars() {
                        push_case_folded(bc, &mut out);
                    }
                } else {
                    out.push_str(base);
                }
                continue;
            }
        }
        if case_fold {
            push_case_folded(ch, &mut out);
        } else {
            out.push(ch);
        }
    }
    out
}

pub fn str_equals_with_opts(a: &str, b: &str, flags: i64) -> bool {
    let case_fold = (flags & STR_EQ_CASE) != 0;
    let diacritics = (flags & STR_EQ_DIACRITICS) != 0;
    if !case_fold && !diacritics {
        return a == b;
    }
    if a.is_ascii() && b.is_ascii() {
        return if case_fold {
            a.eq_ignore_ascii_case(b)
        } else {
            a == b
        };
    }
    fold_string(a, flags) == fold_string(b, flags)
}

fn with_cstr_pair(a: i64, b: i64, f: impl FnOnce(&str, &str) -> bool) -> i64 {
    if a == b {
        return 1;
    }
    if a == 0 || b == 0 {
        return 0;
    }
    let eq = rt::with_arg_cstr_str(a, |sa| rt::with_arg_cstr_str(b, |sb| f(sa, sb)))
        .flatten()
        .unwrap_or(false);
    i64::from(eq)
}

#[no_mangle]
pub extern "C" fn str_eq(a: i64, b: i64) -> i64 {
    rt::guard("str_eq", 0, || with_cstr_pair(a, b, |sa, sb| sa == sb))
}

#[no_mangle]
pub extern "C" fn str_eq_ci(a: i64, b: i64) -> i64 {
    rt::guard("str_eq_ci", 0, || {
        with_cstr_pair(a, b, |sa, sb| str_equals_with_opts(sa, sb, STR_EQ_CASE))
    })
}

#[no_mangle]
pub extern "C" fn str_eq_flat(a: i64, b: i64) -> i64 {
    rt::guard("str_eq_flat", 0, || {
        with_cstr_pair(a, b, |sa, sb| {
            str_equals_with_opts(sa, sb, STR_EQ_CASE | STR_EQ_DIACRITICS)
        })
    })
}

#[no_mangle]
pub extern "C" fn str_eq_opts(a: i64, b: i64, flags: i64) -> i64 {
    rt::guard("str_eq_opts", 0, || {
        with_cstr_pair(a, b, |sa, sb| str_equals_with_opts(sa, sb, flags))
    })
}

#[no_mangle]
pub extern "C" fn str_fold(s: i64, flags: i64) -> i64 {
    rt::guard("str_fold", 0, || {
        let Some(res) = rt::with_arg_cstr_str(s, |src| fold_string(src, flags)) else {
            return 0;
        };
        rt::new_string_bytes(res.as_bytes())
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn exact_case_and_diacritic_modes() {
        assert!(str_equals_with_opts("admin", "admin", 0));
        assert!(!str_equals_with_opts("Admin", "admin", 0));

        // Case-insensitive only (flag 1): diacritics still matter.
        assert!(str_equals_with_opts("Straße", "STRASSE", STR_EQ_CASE));
        assert!(str_equals_with_opts("CAFÉ", "café", STR_EQ_CASE));
        assert!(!str_equals_with_opts("café", "cafe", STR_EQ_CASE));

        // Diacritics flattened only (flag 2): case still matters.
        assert!(str_equals_with_opts("Café", "Cafe", STR_EQ_DIACRITICS));
        assert!(str_equals_with_opts("Cafe\u{0301}", "Cafe", STR_EQ_DIACRITICS));
        assert!(!str_equals_with_opts("Café", "cafe", STR_EQ_DIACRITICS));
        assert!(str_equals_with_opts("Łódź", "Lodz", STR_EQ_DIACRITICS));
        assert!(str_equals_with_opts("Tiếng Việt", "Tieng Viet", STR_EQ_DIACRITICS));

        // Case + diacritics flattened (flag 3).
        let flat = STR_EQ_CASE | STR_EQ_DIACRITICS;
        assert!(str_equals_with_opts("CAFÉ", "cafe\u{0301}", flat));
        assert!(str_equals_with_opts("São Paulo", "sao paulo", flat));
        assert!(str_equals_with_opts("Đà Nẵng", "da nang", flat));
    }

    #[test]
    fn fold_string_preserves_or_folds_case() {
        assert_eq!(fold_string("Crème Brûlée", STR_EQ_DIACRITICS), "Creme Brulee");
        assert_eq!(fold_string("Crème Brûlée", STR_EQ_CASE | STR_EQ_DIACRITICS), "creme brulee");
    }
}
