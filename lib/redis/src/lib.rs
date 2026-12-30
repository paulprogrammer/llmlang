//! redis: pure-Rust Redis / Valkey driver (database driver v2) speaking RESP2/RESP3
//! over `rt::net::TaskStream` + OpenSSL 3 with connection pooling.
//!
//! Linked via `I redis enabled`, any `I redis <sym>`, or literally naming
//! `"redis"` / `"valkey"` in `I db connect`.

use llm_db::{
    register_rust_driver, with_rust_conn, DbConn, DbDriver, DbError, DbParams,
};
use llm_rt_sys as rt;
use std::any::Any;
use std::sync::Arc;

#[cfg(test)]
extern crate llm_memory;

mod cmd;
mod config;
mod pool;
mod wire;

use cmd::{resp_to_soa, tokenize_and_bind};
use config::parse_redis_url;
use pool::{pool_get, run_pool_command, RedisPool};
use wire::RespValue;

struct RedisPoolHandle {
    pool: Result<Arc<RedisPool>, DbError>,
}

impl RedisPoolHandle {
    fn exec_cmd(&self, cmd_str: &str, params: &DbParams<'_>) -> Result<RespValue, DbError> {
        let owned = tokenize_and_bind(cmd_str, params)?;
        let slices: Vec<&[u8]> = owned.iter().map(|v| v.as_slice()).collect();
        run_pool_command(&self.pool, &slices)
    }
}

impl DbConn for RedisPoolHandle {
    fn query(&self, cmd_str: &str, fields_csv: &str, params: &DbParams<'_>) -> Result<i64, DbError> {
        let resp = self.exec_cmd(cmd_str, params)?;
        resp_to_soa(&resp, fields_csv)
    }

    fn exec(&self, cmd_str: &str, params: &DbParams<'_>) -> Result<i64, DbError> {
        let resp = self.exec_cmd(cmd_str, params)?;
        let count = match resp {
            RespValue::Int(n) => n,
            RespValue::Null => 0,
            RespValue::Simple(_) | RespValue::Bulk(_) => 1,
            RespValue::Array(items) => items.len() as i64,
        };
        Ok(count)
    }

    fn as_any(&self) -> &dyn Any {
        self
    }
}

struct RedisDriver(&'static str);

impl DbDriver for RedisDriver {
    fn name(&self) -> &'static str {
        self.0
    }

    fn connect(&self, conn_str: &str) -> Result<Arc<dyn DbConn>, DbError> {
        let pool = match parse_redis_url(conn_str) {
            Ok(cfg) => Ok(pool_get(conn_str, cfg)),
            Err(e) => Err(DbError::new(400, e)),
        };
        Ok(Arc::new(RedisPoolHandle { pool }))
    }
}

static REDIS_DRIVER: RedisDriver = RedisDriver("redis");
static VALKEY_DRIVER: RedisDriver = RedisDriver("valkey");

#[no_mangle]
pub extern "C" fn redis_register() {
    register_rust_driver(&REDIS_DRIVER);
    register_rust_driver(&VALKEY_DRIVER);
}

#[no_mangle]
pub extern "C" fn redis_enabled() -> i64 {
    1
}

fn with_redis_pool<R>(db: i64, f: impl FnOnce(&Result<Arc<RedisPool>, DbError>) -> Result<R, DbError>) -> Result<R, DbError> {
    if db == 0 && rt::error_code() != 0 {
        return Err(DbError::new(rt::error_code(), "redis: invalid connection handle"));
    }
    let Some(pool_res) = with_rust_conn::<RedisPoolHandle, _>(db, |h| h.pool.clone()) else {
        return Err(DbError::new(400, "redis: expected a connection from db connect \"redis\""));
    };
    f(&pool_res)
}

fn resp_to_bytes_vec(val: RespValue) -> Result<Option<Vec<u8>>, DbError> {
    match val {
        RespValue::Null => Ok(None),
        RespValue::Bulk(b) => Ok(Some(b)),
        RespValue::Simple(s) => Ok(Some(s.into_bytes())),
        RespValue::Int(n) => Ok(Some(n.to_string().into_bytes())),
        RespValue::Array(_) => Err(DbError::new(400, "redis: unexpected array response for scalar get")),
    }
}

fn resp_to_int(val: RespValue) -> Result<i64, DbError> {
    match val {
        RespValue::Int(n) => Ok(n),
        RespValue::Simple(s) if s == "OK" || s == "PONG" => Ok(1),
        RespValue::Simple(s) => s
            .trim()
            .parse::<i64>()
            .map_err(|_| DbError::new(400, format!("redis: unexpected status '{}'", s))),
        RespValue::Bulk(b) => {
            let s = std::str::from_utf8(&b).unwrap_or("");
            s.trim()
                .parse::<i64>()
                .map_err(|_| DbError::new(400, "redis: unexpected non-integer bulk reply"))
        }
        RespValue::Null => Ok(0),
        RespValue::Array(_) => Err(DbError::new(400, "redis: unexpected array response for integer op")),
    }
}

#[no_mangle]
pub extern "C" fn redis_get(db: i64, key_ptr: i64) -> i64 {
    rt::guard("redis_get", 0, || {
        let Some(key) = rt::arg_cstr_string(key_ptr) else {
            return rt::new_string("");
        };
        let res = with_redis_pool(db, |pool| {
            let v = run_pool_command(pool, &[b"GET", key.as_bytes()])?;
            resp_to_bytes_vec(v)
        });
        match res {
            Ok(Some(bytes)) => {
                rt::clear_error();
                rt::new_string_bytes(&bytes) as i64
            }
            Ok(None) => {
                rt::set_error(404, "redis: key not found");
                rt::new_string("")
            }
            Err(e) => {
                rt::set_error(e.code, &e.msg);
                rt::new_string("")
            }
        }
    })
}

#[no_mangle]
pub extern "C" fn redis_get_bytes(db: i64, key_ptr: i64) -> i64 {
    rt::guard("redis_get_bytes", 0, || {
        let Some(key) = rt::arg_cstr_string(key_ptr) else {
            return 0;
        };
        let res = with_redis_pool(db, |pool| {
            let v = run_pool_command(pool, &[b"GET", key.as_bytes()])?;
            resp_to_bytes_vec(v)
        });
        match res {
            Ok(Some(bytes)) => {
                rt::clear_error();
                rt::new_bytes(&bytes)
            }
            Ok(None) => {
                rt::set_error(404, "redis: key not found");
                0
            }
            Err(e) => {
                rt::set_error(e.code, &e.msg);
                0
            }
        }
    })
}

fn do_set_bytes(db: i64, key: &[u8], val: &[u8], ttl_s: i64) -> i64 {
    if ttl_s < 0 {
        rt::set_error(400, "redis set: ttl_s must be non-negative");
        return 0;
    }
    let res = with_redis_pool(db, |pool| {
        let v = if ttl_s > 0 {
            let ttl_str = ttl_s.to_string();
            run_pool_command(pool, &[b"SET", key, val, b"EX", ttl_str.as_bytes()])?
        } else {
            run_pool_command(pool, &[b"SET", key, val])?
        };
        resp_to_int(v)
    });
    match res {
        Ok(n) => {
            rt::clear_error();
            n
        }
        Err(e) => {
            rt::set_error(e.code, &e.msg);
            0
        }
    }
}

#[no_mangle]
pub extern "C" fn redis_set(db: i64, key_ptr: i64, val_ptr: i64, ttl_s: i64) -> i64 {
    rt::guard("redis_set", 0, || {
        let Some(key) = rt::arg_cstr_string(key_ptr) else {
            return 0;
        };
        let Some(val) = rt::arg_cstr_string(val_ptr) else {
            return 0;
        };
        do_set_bytes(db, key.as_bytes(), val.as_bytes(), ttl_s)
    })
}

#[no_mangle]
pub extern "C" fn redis_set_bytes(db: i64, key_ptr: i64, val_ptr: i64, ttl_s: i64) -> i64 {
    rt::guard("redis_set_bytes", 0, || {
        let Some(key) = rt::arg_cstr_string(key_ptr) else {
            return 0;
        };
        let Some(val) = rt::arg_bytes_vec(val_ptr) else {
            rt::set_error(400, "redis set_bytes: expected bytes value");
            return 0;
        };
        do_set_bytes(db, key.as_bytes(), &val, ttl_s)
    })
}

#[no_mangle]
pub extern "C" fn redis_del(db: i64, key_ptr: i64) -> i64 {
    rt::guard("redis_del", 0, || {
        let Some(key) = rt::arg_cstr_string(key_ptr) else {
            return 0;
        };
        let res = with_redis_pool(db, |pool| {
            let v = run_pool_command(pool, &[b"DEL", key.as_bytes()])?;
            resp_to_int(v)
        });
        match res {
            Ok(n) => {
                rt::clear_error();
                n
            }
            Err(e) => {
                rt::set_error(e.code, &e.msg);
                0
            }
        }
    })
}

#[no_mangle]
pub extern "C" fn redis_ttl(db: i64, key_ptr: i64) -> i64 {
    rt::guard("redis_ttl", -2, || {
        let Some(key) = rt::arg_cstr_string(key_ptr) else {
            return -2;
        };
        let res = with_redis_pool(db, |pool| {
            let v = run_pool_command(pool, &[b"TTL", key.as_bytes()])?;
            resp_to_int(v)
        });
        match res {
            Ok(n) => {
                rt::clear_error();
                n
            }
            Err(e) => {
                rt::set_error(e.code, &e.msg);
                -2
            }
        }
    })
}

#[no_mangle]
pub extern "C" fn redis_expire(db: i64, key_ptr: i64, ttl_s: i64) -> i64 {
    rt::guard("redis_expire", 0, || {
        if ttl_s < 0 {
            rt::set_error(400, "redis expire: ttl_s must be non-negative");
            return 0;
        }
        let Some(key) = rt::arg_cstr_string(key_ptr) else {
            return 0;
        };
        let res = with_redis_pool(db, |pool| {
            let ttl_str = ttl_s.to_string();
            let v = run_pool_command(pool, &[b"EXPIRE", key.as_bytes(), ttl_str.as_bytes()])?;
            resp_to_int(v)
        });
        match res {
            Ok(n) => {
                rt::clear_error();
                n
            }
            Err(e) => {
                rt::set_error(e.code, &e.msg);
                0
            }
        }
    })
}

#[no_mangle]
pub extern "C" fn redis_incr(db: i64, key_ptr: i64, delta: i64) -> i64 {
    rt::guard("redis_incr", 0, || {
        let Some(key) = rt::arg_cstr_string(key_ptr) else {
            return 0;
        };
        let res = with_redis_pool(db, |pool| {
            let v = if delta == 1 {
                run_pool_command(pool, &[b"INCR", key.as_bytes()])?
            } else {
                let d_str = delta.to_string();
                run_pool_command(pool, &[b"INCRBY", key.as_bytes(), d_str.as_bytes()])?
            };
            resp_to_int(v)
        });
        match res {
            Ok(n) => {
                rt::clear_error();
                n
            }
            Err(e) => {
                rt::set_error(e.code, &e.msg);
                0
            }
        }
    })
}

#[no_mangle]
pub extern "C" fn redis_ping(db: i64) -> i64 {
    rt::guard("redis_ping", 0, || {
        let res = with_redis_pool(db, |pool| {
            let v = run_pool_command(pool, &[b"PING"])?;
            resp_to_int(v)
        });
        match res {
            Ok(n) => {
                rt::clear_error();
                n
            }
            Err(e) => {
                rt::set_error(e.code, &e.msg);
                0
            }
        }
    })
}

#[no_mangle]
pub extern "C" fn redis_stats(db: i64) -> i64 {
    rt::guard("redis_stats", 0, || {
        let res = with_redis_pool(db, |pool_res| {
            let pool = pool_res.as_ref().map_err(Clone::clone)?;
            let st = pool.state.lock();
            Ok(format!(
                "{{\"max\":{},\"open\":{},\"idle\":{},\"in_use\":{},\"waiting\":{},\"created\":{},\"timeouts\":{}}}",
                pool.max, st.open, st.idle.len(), st.in_use, st.waiting, st.created, st.timeouts
            ))
        });
        match res {
            Ok(json) => {
                rt::clear_error();
                rt::new_string(&json)
            }
            Err(e) => {
                rt::set_error(e.code, &e.msg);
                rt::new_string("")
            }
        }
    })
}

#[cfg(test)]
mod tests {
    use super::cmd::tokenize_and_bind;
    use super::config::{map_redis_error, parse_redis_url, RedisSslMode};
    use super::wire::{encode_command, read_resp_value, RespValue};
    use bytes::BytesMut;
    use llm_db::DbParams;
    use std::io::{Read, Write};
    use std::net::TcpListener;
    use std::thread;

    #[test]
    fn url_parsing_and_tls_safety() {
        let cfg = parse_redis_url("redis://alice:p%40ss@127.0.0.1:6380/2?connect_timeout=3").unwrap();
        assert_eq!(cfg.host, "127.0.0.1");
        assert_eq!(cfg.port, 6380);
        assert_eq!(cfg.username, "alice");
        assert_eq!(cfg.password, "p@ss");
        assert_eq!(cfg.db, 2);
        assert_eq!(cfg.sslmode, RedisSslMode::Disable);
        assert_eq!(cfg.connect_timeout_ms, Some(3000));

        let tls = parse_redis_url("valkeys://[::1]/5?sslmode=verify-ca").unwrap();
        assert_eq!(tls.host, "::1");
        assert_eq!(tls.port, 6379);
        assert_eq!(tls.db, 5);
        assert_eq!(tls.sslmode, RedisSslMode::VerifyCa);

        let err = parse_redis_url("rediss://localhost:6379?sslmode=disable").unwrap_err();
        assert!(err.contains("sslmode=disable"));

        let u = parse_redis_url("unix:///tmp/valkey.sock?db=4").unwrap();
        assert_eq!(u.unix_path.as_deref(), Some("/tmp/valkey.sock"));
        assert_eq!(u.db, 4);
    }

    #[test]
    fn error_mapping_and_tokenizer() {
        assert_eq!(map_redis_error("NOAUTH Authentication required."), 401);
        assert_eq!(map_redis_error("WRONGPASS invalid"), 401);
        assert_eq!(map_redis_error("NOPERM user has no permissions"), 403);
        assert_eq!(map_redis_error("READONLY can't write against replica"), 503);
        assert_eq!(map_redis_error("WRONGTYPE Operation against key"), 400);

        let toks = tokenize_and_bind("SET \"k 1\" 'v\\n2'", &DbParams::empty()).unwrap();
        assert_eq!(toks, vec![b"SET".to_vec(), b"k 1".to_vec(), b"v\n2".to_vec()]);
    }

    #[test]
    fn resp_roundtrip_and_crlf_injection_safe_loopback() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let t = thread::spawn(move || {
            let (mut srv, _) = listener.accept().unwrap();
            let mut req = [0u8; 256];
            let n = srv.read(&mut req).unwrap();
            assert_eq!(
                &req[..n],
                b"*3\r\n$3\r\nSET\r\n$3\r\nfoo\r\n$8\r\na\r\nDEL x\r\n"
            );
            srv.write_all(b"+OK\r\n$5\r\nhi\0!!\r\n:-2\r\n$-1\r\n*2\r\n$1\r\na\r\n:7\r\n")
                .unwrap();
        });

        let mut client = std::net::TcpStream::connect(addr).unwrap();
        let injected = b"a\r\nDEL x";
        let frame = encode_command(&[b"SET", b"foo", injected]);
        client.write_all(&frame).unwrap();
        client.flush().unwrap();

        let mut buf = BytesMut::new();
        assert_eq!(
            read_resp_value(&mut buf, &mut client, 1024, 0).unwrap(),
            RespValue::Simple("OK".into())
        );
        assert_eq!(
            read_resp_value(&mut buf, &mut client, 1024, 0).unwrap(),
            RespValue::Bulk(b"hi\0!!".to_vec())
        );
        assert_eq!(
            read_resp_value(&mut buf, &mut client, 1024, 0).unwrap(),
            RespValue::Int(-2)
        );
        assert_eq!(
            read_resp_value(&mut buf, &mut client, 1024, 0).unwrap(),
            RespValue::Null
        );
        assert_eq!(
            read_resp_value(&mut buf, &mut client, 1024, 0).unwrap(),
            RespValue::Array(vec![RespValue::Bulk(b"a".to_vec()), RespValue::Int(7)])
        );
        t.join().unwrap();
    }
}
