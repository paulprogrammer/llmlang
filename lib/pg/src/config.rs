use llm_rt_sys::util::percent_decode;

// --- URL & config parsing ---------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum SslMode {
    Disable,
    Allow,
    Prefer,
    Require,
    VerifyCa,
    VerifyFull,
}

impl SslMode {
    pub(crate) fn parse(s: &str) -> Result<Self, String> {
        match s {
            "disable" => Ok(SslMode::Disable),
            "allow" => Ok(SslMode::Allow),
            "prefer" => Ok(SslMode::Prefer),
            "require" => Ok(SslMode::Require),
            "verify-ca" => Ok(SslMode::VerifyCa),
            "verify-full" => Ok(SslMode::VerifyFull),
            other => Err(format!("invalid sslmode '{}'", other)),
        }
    }
}

#[derive(Debug, Clone)]
pub(crate) struct PgConfig {
    pub host: String,
    pub hostaddr: Option<String>,
    pub port: u16,
    pub user: String,
    pub password: String,
    pub dbname: String,
    pub sslmode: SslMode,
    pub sslmode_explicit: bool,
    pub sslrootcert: Option<String>,
    pub sslcert: Option<String>,
    pub sslkey: Option<String>,
    pub options: Option<String>,
    pub application_name: String,
    pub connect_timeout_ms: Option<i64>,
}

pub(crate) fn parse_pg_url(url: &str) -> Result<PgConfig, String> {
    let rest = url
        .strip_prefix("postgresql://")
        .or_else(|| url.strip_prefix("postgres://"))
        .ok_or_else(|| "pg: URL must start with postgresql:// or postgres://".to_string())?;

    let (before_q, query) = match rest.split_once('?') {
        Some((a, b)) => (a, Some(b)),
        None => (rest, None),
    };
    let (authority, path_db) = match before_q.split_once('/') {
        Some((a, b)) => (a, Some(b)),
        None => (before_q, None),
    };
    let (userinfo, hostport) = match authority.rsplit_once('@') {
        Some((u, h)) => (Some(u), h),
        None => (None, authority),
    };

    let mut user = std::env::var("PGUSER")
        .or_else(|_| std::env::var("USER"))
        .unwrap_or_else(|_| "postgres".to_string());
    let mut password = std::env::var("PGPASSWORD").unwrap_or_default();
    if let Some(ui) = userinfo {
        match ui.split_once(':') {
            Some((u, p)) => {
                if !u.is_empty() {
                    user = percent_decode(u);
                }
                password = percent_decode(p);
            }
            None => {
                if !ui.is_empty() {
                    user = percent_decode(ui);
                }
            }
        }
    }

    let mut host = std::env::var("PGHOST").unwrap_or_else(|_| "localhost".to_string());
    let mut port: u16 = std::env::var("PGPORT")
        .ok()
        .and_then(|s| s.parse().ok())
        .unwrap_or(5432);

    if !hostport.is_empty() {
        if let Some(after_bracket) = hostport.strip_prefix('[') {
            let (h, tail) = after_bracket
                .split_once(']')
                .ok_or_else(|| "pg: invalid IPv6 host in URL".to_string())?;
            host = percent_decode(h);
            if let Some(p_str) = tail.strip_prefix(':') {
                if !p_str.is_empty() {
                    port = p_str
                        .parse()
                        .map_err(|_| format!("pg: invalid port '{}'", p_str))?;
                }
            }
        } else if let Some((h, p_str)) = hostport.rsplit_once(':') {
            if !h.is_empty() {
                host = percent_decode(h);
            }
            if !p_str.is_empty() {
                port = p_str
                    .parse()
                    .map_err(|_| format!("pg: invalid port '{}'", p_str))?;
            }
        } else {
            host = percent_decode(hostport);
        }
    }

    let mut dbname = path_db
        .filter(|s| !s.is_empty())
        .map(percent_decode)
        .or_else(|| std::env::var("PGDATABASE").ok().filter(|s| !s.is_empty()))
        .unwrap_or_else(|| user.clone());

    let env_sslmode = std::env::var("PGSSLMODE")
        .ok()
        .filter(|s| !s.is_empty())
        .map(|s| SslMode::parse(&s))
        .transpose()?;
    let mut sslmode_explicit = env_sslmode.is_some();
    let mut sslmode = env_sslmode.unwrap_or(SslMode::Prefer);
    let mut sslrootcert = std::env::var("PGSSLROOTCERT")
        .ok()
        .filter(|s| !s.is_empty());
    let mut sslcert = std::env::var("PGSSLCERT").ok().filter(|s| !s.is_empty());
    let mut sslkey = std::env::var("PGSSLKEY").ok().filter(|s| !s.is_empty());
    let mut hostaddr: Option<String> = None;
    let mut options: Option<String> = None;
    let mut application_name = "llmlang".to_string();
    let mut connect_timeout_ms: Option<i64> = None;

    if let Some(q) = query {
        for pair in q.split('&') {
            if pair.is_empty() {
                continue;
            }
            let (k, v) = match pair.split_once('=') {
                Some((k, v)) => (k, percent_decode(v)),
                None => (pair, String::new()),
            };
            match k {
                "host" => host = v,
                "hostaddr" => {
                    if !v.is_empty() {
                        hostaddr = Some(v);
                    }
                }
                "port" => {
                    if !v.is_empty() {
                        port = v.parse().map_err(|_| format!("pg: invalid port '{}'", v))?;
                    }
                }
                "user" => user = v,
                "password" => password = v,
                "dbname" => dbname = v,
                "sslmode" => {
                    sslmode = SslMode::parse(&v)?;
                    sslmode_explicit = true;
                }
                "sslrootcert" => {
                    if !v.is_empty() {
                        sslrootcert = Some(v);
                    }
                }
                "sslcert" => {
                    if !v.is_empty() {
                        sslcert = Some(v);
                    }
                }
                "sslkey" => {
                    if !v.is_empty() {
                        sslkey = Some(v);
                    }
                }
                "options" => {
                    if !v.is_empty() {
                        options = Some(v);
                    }
                }
                "application_name" => {
                    if !v.is_empty() {
                        application_name = v;
                    }
                }
                "connect_timeout" => {
                    if let Ok(sec) = v.parse::<i64>() {
                        if sec > 0 {
                            connect_timeout_ms = Some(sec.saturating_mul(1000));
                        }
                    }
                }
                _ => {}
            }
        }
    }

    Ok(PgConfig {
        host,
        hostaddr,
        port,
        user,
        password,
        dbname,
        sslmode,
        sslmode_explicit,
        sslrootcert,
        sslcert,
        sslkey,
        options,
        application_name,
        connect_timeout_ms,
    })
}

// --- SQLSTATE to HTTP-style code --------------------------------------------

pub(crate) fn map_sqlstate(st: &str) -> i32 {
    if st.len() != 5 {
        return 500;
    }
    if st.starts_with("23") {
        return 409; // integrity constraint
    }
    if st == "40001" || st == "40P01" {
        return 503; // serialization, deadlock: retry
    }
    if st == "57014" {
        return 504; // statement timeout / canceled
    }
    if st == "55P03" {
        return 503; // lock not available
    }
    if st.starts_with("08") || st.starts_with("53") || st.starts_with("57P") {
        return 503;
    }
    if st.starts_with("28") {
        return 503; // auth failure: config, not caller
    }
    if st.starts_with("42") || st.starts_with("22") || st.starts_with("2F") {
        return 400;
    }
    if st == "25P02" {
        return 409; // in failed transaction
    }
    500
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sqlstate_mapping() {
        assert_eq!(map_sqlstate("23505"), 409);
        assert_eq!(map_sqlstate("40001"), 503);
        assert_eq!(map_sqlstate("40P01"), 503);
        assert_eq!(map_sqlstate("57014"), 504);
        assert_eq!(map_sqlstate("55P03"), 503);
        assert_eq!(map_sqlstate("08006"), 503);
        assert_eq!(map_sqlstate("28P01"), 503);
        assert_eq!(map_sqlstate("42601"), 400);
        assert_eq!(map_sqlstate("25P02"), 409);
        assert_eq!(map_sqlstate("XX000"), 500);
        assert_eq!(map_sqlstate("bad"), 500);
    }

    #[test]
    fn url_parsing_valid_and_invalid() {
        let cfg = parse_pg_url(
            "postgresql://ap:s3cret%2Fwith%40odd%3Achars@localhost:15432/ledger?sslmode=verify-full&sslrootcert=/tmp/ca.crt",
        )
        .unwrap();
        assert_eq!(cfg.user, "ap");
        assert_eq!(cfg.password, "s3cret/with@odd:chars");
        assert_eq!(cfg.host, "localhost");
        assert_eq!(cfg.port, 15432);
        assert_eq!(cfg.dbname, "ledger");
        assert_eq!(cfg.sslmode, SslMode::VerifyFull);
        assert!(cfg.sslmode_explicit);
        assert_eq!(cfg.sslrootcert.as_deref(), Some("/tmp/ca.crt"));

        let cfg_implicit = parse_pg_url("postgresql://localhost/ledger").unwrap();
        assert_eq!(cfg_implicit.sslmode, SslMode::Prefer);
        assert!(!cfg_implicit.sslmode_explicit);

        assert!(parse_pg_url("mysql://ap@localhost/ledger").is_err());
        assert!(parse_pg_url("postgresql://localhost:notaport/db").is_err());
        assert!(parse_pg_url("postgresql://[::1/db").is_err());
        assert!(parse_pg_url("postgresql://localhost/db?sslmode=bogus").is_err());
    }
}
