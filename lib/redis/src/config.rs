use llm_rt_sys::util::percent_decode;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum RedisSslMode {
    Disable,
    Require,
    VerifyCa,
    VerifyFull,
}

impl RedisSslMode {
    pub(crate) fn parse(s: &str) -> Result<Self, String> {
        match s {
            "disable" => Ok(RedisSslMode::Disable),
            "require" => Ok(RedisSslMode::Require),
            "verify-ca" => Ok(RedisSslMode::VerifyCa),
            "verify-full" => Ok(RedisSslMode::VerifyFull),
            other => Err(format!("redis: invalid sslmode '{}'", other)),
        }
    }
}

#[derive(Debug, Clone)]
pub(crate) struct RedisConfig {
    pub host: String,
    pub unix_path: Option<String>,
    pub port: u16,
    pub username: String,
    pub password: String,
    pub db: u32,
    pub sslmode: RedisSslMode,
    pub sslrootcert: Option<String>,
    pub sslcert: Option<String>,
    pub sslkey: Option<String>,
    pub connect_timeout_ms: Option<i64>,
}

pub(crate) fn parse_redis_url(url: &str) -> Result<RedisConfig, String> {
    let (is_tls_scheme, is_unix_scheme, rest) = if let Some(r) = url.strip_prefix("rediss://") {
        (true, false, r)
    } else if let Some(r) = url.strip_prefix("valkeys://") {
        (true, false, r)
    } else if let Some(r) = url.strip_prefix("redis://") {
        (false, false, r)
    } else if let Some(r) = url.strip_prefix("valkey://") {
        (false, false, r)
    } else if let Some(r) = url.strip_prefix("unix://") {
        (false, true, r)
    } else {
        return Err(
            "redis: URL must start with redis://, rediss://, valkey://, valkeys://, or unix://"
                .to_string(),
        );
    };

    let (before_q, query) = match rest.split_once('?') {
        Some((a, b)) => (a, Some(b)),
        None => (rest, None),
    };

    let mut host = "localhost".to_string();
    let mut unix_path: Option<String> = None;
    let mut port: u16 = 6379;
    let mut username = String::new();
    let mut password = String::new();
    let mut db: u32 = 0;
    let mut sslmode = if is_tls_scheme {
        RedisSslMode::VerifyFull
    } else {
        RedisSslMode::Disable
    };
    let mut sslrootcert: Option<String> = std::env::var("REDIS_SSLROOTCERT")
        .ok()
        .filter(|s| !s.is_empty());
    let mut sslcert: Option<String> = None;
    let mut sslkey: Option<String> = None;
    let mut connect_timeout_ms: Option<i64> = None;

    if is_unix_scheme {
        if before_q.is_empty() {
            return Err("redis: unix:// URL requires a socket path".to_string());
        }
        unix_path = Some(percent_decode(before_q));
    } else {
        let (authority, path_db) = match before_q.split_once('/') {
            Some((a, b)) => (a, Some(b)),
            None => (before_q, None),
        };
        let (userinfo, hostport) = match authority.rsplit_once('@') {
            Some((u, h)) => (Some(u), h),
            None => (None, authority),
        };
        if let Some(ui) = userinfo {
            match ui.split_once(':') {
                Some((u, p)) => {
                    username = percent_decode(u);
                    password = percent_decode(p);
                }
                None => {
                    // Redis URI convention: `@` with single field may be password if no colon.
                    password = percent_decode(ui);
                }
            }
        }
        if !hostport.is_empty() {
            if let Some(after_bracket) = hostport.strip_prefix('[') {
                let (h, tail) = after_bracket
                    .split_once(']')
                    .ok_or_else(|| "redis: invalid IPv6 host in URL".to_string())?;
                host = percent_decode(h);
                if let Some(p_str) = tail.strip_prefix(':') {
                    if !p_str.is_empty() {
                        port = p_str
                            .parse()
                            .map_err(|_| format!("redis: invalid port '{}'", p_str))?;
                    }
                }
            } else if let Some((h, p_str)) = hostport.rsplit_once(':') {
                if !h.is_empty() {
                    host = percent_decode(h);
                }
                if !p_str.is_empty() {
                    port = p_str
                        .parse()
                        .map_err(|_| format!("redis: invalid port '{}'", p_str))?;
                }
            } else {
                host = percent_decode(hostport);
            }
        }
        if let Some(p) = path_db.filter(|s| !s.is_empty()) {
            db = p
                .parse::<u32>()
                .map_err(|_| format!("redis: invalid database index '{}'", p))?;
        }
    }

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
                "db" => {
                    if !v.is_empty() {
                        db = v
                            .parse::<u32>()
                            .map_err(|_| format!("redis: invalid db '{}'", v))?;
                    }
                }
                "sslmode" => {
                    let parsed = RedisSslMode::parse(&v)?;
                    if is_tls_scheme && parsed == RedisSslMode::Disable {
                        return Err(
                            "redis: sslmode=disable is not permitted on rediss:// or valkeys:// URLs"
                                .to_string(),
                        );
                    }
                    sslmode = parsed;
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
                "connect_timeout" => {
                    if !v.is_empty() {
                        let secs: i64 = v.parse().map_err(|_| {
                            format!("redis: invalid connect_timeout '{}'", v)
                        })?;
                        if secs > 0 {
                            connect_timeout_ms = Some(secs.saturating_mul(1000));
                        }
                    }
                }
                _ => {}
            }
        }
    }

    Ok(RedisConfig {
        host,
        unix_path,
        port,
        username,
        password,
        db,
        sslmode,
        sslrootcert,
        sslcert,
        sslkey,
        connect_timeout_ms,
    })
}

pub(crate) fn map_redis_error(msg: &str) -> i32 {
    let prefix = msg.split_whitespace().next().unwrap_or("");
    match prefix {
        "NOAUTH" | "WRONGPASS" => 401,
        "NOPERM" => 403,
        "OOM" | "LOADING" | "BUSY" | "READONLY" | "CLUSTERDOWN" | "TRYAGAIN" | "MASTERDOWN" => 503,
        _ => 400,
    }
}
