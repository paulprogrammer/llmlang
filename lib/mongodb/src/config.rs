use llm_rt_sys::util::percent_decode;

#[derive(Debug, Clone)]
pub(crate) struct MongoConfig {
    pub host: String,
    pub port: u16,
    pub username: String,
    pub password: String,
    pub db: String,
    pub auth_source: String,
    pub tls: bool,
    pub tls_allow_invalid_certs: bool,
    pub tls_ca_file: Option<String>,
    pub tls_cert_file: Option<String>,
    pub tls_key_file: Option<String>,
    pub connect_timeout_ms: Option<i64>,
}

fn parse_bool_opt(k: &str, v: &str) -> Result<bool, String> {
    match v {
        "true" | "1" => Ok(true),
        "false" | "0" => Ok(false),
        other => Err(format!("mongodb: invalid boolean '{}' for {}", other, k)),
    }
}

pub(crate) fn parse_mongo_url(url: &str) -> Result<MongoConfig, String> {
    let rest = if let Some(r) = url.strip_prefix("mongodb://") {
        r
    } else if url.starts_with("mongodb+srv://") {
        return Err("mongodb: mongodb+srv:// is not supported; use mongodb://host[:port]/db".to_string());
    } else {
        return Err("mongodb: URL must start with mongodb://".to_string());
    };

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

    let mut username = String::new();
    let mut password = String::new();
    if let Some(ui) = userinfo {
        match ui.split_once(':') {
            Some((u, p)) => {
                username = percent_decode(u);
                password = percent_decode(p);
            }
            None => {
                username = percent_decode(ui);
            }
        }
    }

    let first_host = hostport.split(',').next().unwrap_or("");
    let mut host = "localhost".to_string();
    let mut port: u16 = 27017;
    if !first_host.is_empty() {
        if let Some(after_bracket) = first_host.strip_prefix('[') {
            let (h, tail) = after_bracket
                .split_once(']')
                .ok_or_else(|| "mongodb: invalid IPv6 host in URL".to_string())?;
            host = percent_decode(h);
            if let Some(p_str) = tail.strip_prefix(':') {
                if !p_str.is_empty() {
                    port = p_str
                        .parse()
                        .map_err(|_| format!("mongodb: invalid port '{}'", p_str))?;
                }
            }
        } else if let Some((h, p_str)) = first_host.rsplit_once(':') {
            if !h.is_empty() {
                host = percent_decode(h);
            }
            if !p_str.is_empty() {
                port = p_str
                    .parse()
                    .map_err(|_| format!("mongodb: invalid port '{}'", p_str))?;
            }
        } else {
            host = percent_decode(first_host);
        }
    }

    let db = path_db
        .filter(|s| !s.is_empty())
        .map(percent_decode)
        .unwrap_or_else(|| "admin".to_string());
    let mut auth_source: Option<String> = None;
    let mut tls = false;
    let mut tls_allow_invalid_certs = false;
    let mut tls_ca_file: Option<String> = std::env::var("MONGODB_TLS_CA_FILE")
        .ok()
        .filter(|s| !s.is_empty());
    let mut tls_cert_file: Option<String> = None;
    let mut tls_key_file: Option<String> = None;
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
                "tls" | "ssl" => tls = parse_bool_opt(k, &v)?,
                "tlsAllowInvalidCertificates" => tls_allow_invalid_certs = parse_bool_opt(k, &v)?,
                "tlsCAFile" | "sslrootcert" => {
                    if !v.is_empty() {
                        tls_ca_file = Some(v);
                    }
                }
                "tlsCertificateKeyFile" => {
                    if !v.is_empty() {
                        tls_cert_file = Some(v.clone());
                        tls_key_file = Some(v);
                    }
                }
                "sslcert" => {
                    if !v.is_empty() {
                        tls_cert_file = Some(v);
                    }
                }
                "sslkey" => {
                    if !v.is_empty() {
                        tls_key_file = Some(v);
                    }
                }
                "authSource" => {
                    if !v.is_empty() {
                        auth_source = Some(v);
                    }
                }
                "connectTimeoutMS" => {
                    if !v.is_empty() {
                        let ms: i64 = v
                            .parse()
                            .map_err(|_| format!("mongodb: invalid connectTimeoutMS '{}'", v))?;
                        if ms > 0 {
                            connect_timeout_ms = Some(ms);
                        }
                    }
                }
                _ => {}
            }
        }
    }

    let auth_source = auth_source.unwrap_or_else(|| {
        if db.is_empty() {
            "admin".to_string()
        } else {
            db.clone()
        }
    });

    Ok(MongoConfig {
        host,
        port,
        username,
        password,
        db,
        auth_source,
        tls,
        tls_allow_invalid_certs,
        tls_ca_file,
        tls_cert_file,
        tls_key_file,
        connect_timeout_ms,
    })
}

pub(crate) fn map_mongo_code(code: i32) -> i32 {
    match code {
        11000 | 11001 => 409,
        13 => 403,
        18 => 401,
        26 => 404,
        50 => 504,
        2 | 9 | 14 | 40415 => 400,
        6 | 7 | 89 | 91 | 189 | 10107 | 11600 | 13435 => 503,
        _ => 500,
    }
}
