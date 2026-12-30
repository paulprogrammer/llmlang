//! mongodb: pure-Rust MongoDB driver (database driver v2) speaking OP_MSG + BSON
//! + SCRAM-SHA-256 over `rt::net::TaskStream` + OpenSSL 3 with connection pooling.
//!
//! Linked via `I mongodb enabled`, any `I mongodb <sym>`, or literally naming
//! `"mongodb"` / `"mongo"` in `I db connect`.

use llm_db::{
    register_rust_driver, with_rust_conn, DbConn, DbDriver, DbError, DbParams,
};
use llm_rt_sys as rt;
use serde_json::Value;
use std::any::Any;
use std::sync::Arc;

#[cfg(test)]
extern crate llm_memory;

mod bson;
mod config;
mod pool;
mod wire;

use bson::{
    bson_to_json, doc_get, doc_get_i64, doc_get_str, doc_to_json_string, parse_command_template,
    project_docs_to_soa, BsonDoc, BsonValue,
};
use config::parse_mongo_url;
use pool::{pool_get, run_checked_command, with_leased_conn, MongoPool};
use wire::check_cmd_ok;

struct MongoPoolHandle {
    pool: Result<Arc<MongoPool>, DbError>,
}

fn ensure_db_field(doc: &mut BsonDoc, default_db: &str) {
    if doc_get(doc, "$db").is_none() {
        doc.push(("$db".to_string(), BsonValue::String(default_db.to_string())));
    }
}

fn extract_batch_docs(arr: &[BsonValue]) -> Vec<BsonDoc> {
    arr.iter()
        .filter_map(|v| match v {
            BsonValue::Document(d) => Some(d.clone()),
            _ => None,
        })
        .collect()
}

fn drain_cursor_docs(
    pool_res: &Result<Arc<MongoPool>, DbError>,
    cmd: &mut BsonDoc,
) -> Result<(BsonDoc, Option<Vec<BsonDoc>>), DbError> {
    with_leased_conn(pool_res, |wire, pool, deadline| {
        ensure_db_field(cmd, &pool.cfg.db);
        let db_name = doc_get_str(cmd, "$db")
            .unwrap_or(&pool.cfg.db)
            .to_string();
        let reply = wire.run_command(cmd, deadline)?;
        check_cmd_ok(&reply)?;

        let Some(BsonValue::Document(cursor)) = doc_get(&reply, "cursor") else {
            return Ok((reply, None));
        };

        let mut docs = Vec::new();
        if let Some(BsonValue::Array(first)) = doc_get(cursor, "firstBatch") {
            if first.len() > pool.max_rows {
                return Err(DbError::new(
                    413,
                    format!(
                        "mongodb: result exceeds MONGODB_MAX_ROWS={}; add limit",
                        pool.max_rows
                    ),
                ));
            }
            docs.extend(extract_batch_docs(first));
        }

        let mut cursor_id = doc_get_i64(cursor, "id").unwrap_or(0);
        let ns = doc_get_str(cursor, "ns").unwrap_or("").to_string();
        let coll = ns.split_once('.').map(|(_, c)| c).unwrap_or(&ns).to_string();

        while cursor_id != 0 {
            let gm: BsonDoc = vec![
                ("getMore".to_string(), BsonValue::Int64(cursor_id)),
                ("collection".to_string(), BsonValue::String(coll.clone())),
                ("$db".to_string(), BsonValue::String(db_name.clone())),
            ];
            let gm_rep = wire.run_command(&gm, deadline)?;
            check_cmd_ok(&gm_rep)?;
            let Some(BsonValue::Document(gm_cur)) = doc_get(&gm_rep, "cursor") else {
                break;
            };
            if let Some(BsonValue::Array(next_batch)) = doc_get(gm_cur, "nextBatch") {
                if docs.len() + next_batch.len() > pool.max_rows {
                    let kill: BsonDoc = vec![
                        ("killCursors".to_string(), BsonValue::String(coll.clone())),
                        (
                            "cursors".to_string(),
                            BsonValue::Array(vec![BsonValue::Int64(cursor_id)]),
                        ),
                        ("$db".to_string(), BsonValue::String(db_name.clone())),
                    ];
                    let _ = wire.run_command(&kill, deadline);
                    return Err(DbError::new(
                        413,
                        format!(
                            "mongodb: result exceeds MONGODB_MAX_ROWS={}; add limit",
                            pool.max_rows
                        ),
                    ));
                }
                docs.extend(extract_batch_docs(next_batch));
            }
            cursor_id = doc_get_i64(gm_cur, "id").unwrap_or(0);
        }

        Ok((reply, Some(docs)))
    })
}

impl DbConn for MongoPoolHandle {
    fn query(&self, cmd_json: &str, fields_csv: &str, params: &DbParams<'_>) -> Result<i64, DbError> {
        let mut cmd = parse_command_template(cmd_json, params)?;
        let (reply, cursor_docs) = drain_cursor_docs(&self.pool, &mut cmd)?;
        let docs = match cursor_docs {
            Some(list) => list,
            None => vec![reply],
        };
        Ok(project_docs_to_soa(&docs, fields_csv))
    }

    fn exec(&self, cmd_json: &str, params: &DbParams<'_>) -> Result<i64, DbError> {
        let mut cmd = parse_command_template(cmd_json, params)?;
        let db_name = self
            .pool
            .as_ref()
            .map(|p| p.cfg.db.clone())
            .unwrap_or_else(|_| "admin".to_string());
        ensure_db_field(&mut cmd, &db_name);
        let reply = run_checked_command(&self.pool, &cmd)?;
        let count = doc_get_i64(&reply, "nModified")
            .or_else(|| doc_get_i64(&reply, "n"))
            .unwrap_or(1);
        Ok(count)
    }

    fn as_any(&self) -> &dyn Any {
        self
    }
}

struct MongoDriver(&'static str);

impl DbDriver for MongoDriver {
    fn name(&self) -> &'static str {
        self.0
    }

    fn connect(&self, conn_str: &str) -> Result<Arc<dyn DbConn>, DbError> {
        let pool = match parse_mongo_url(conn_str) {
            Ok(cfg) => Ok(pool_get(conn_str, cfg)),
            Err(e) => Err(DbError::new(400, e)),
        };
        Ok(Arc::new(MongoPoolHandle { pool }))
    }
}

static MONGODB_DRIVER: MongoDriver = MongoDriver("mongodb");
static MONGO_ALIAS_DRIVER: MongoDriver = MongoDriver("mongo");

#[no_mangle]
pub extern "C" fn mongodb_register() {
    register_rust_driver(&MONGODB_DRIVER);
    register_rust_driver(&MONGO_ALIAS_DRIVER);
}

#[no_mangle]
pub extern "C" fn mongodb_enabled() -> i64 {
    1
}

fn with_mongo_pool<R>(
    db: i64,
    f: impl FnOnce(&Result<Arc<MongoPool>, DbError>) -> Result<R, DbError>,
) -> Result<R, DbError> {
    if db == 0 && rt::error_code() != 0 {
        return Err(DbError::new(rt::error_code(), "mongodb: invalid connection handle"));
    }
    let Some(pool_res) = with_rust_conn::<MongoPoolHandle, _>(db, |h| h.pool.clone()) else {
        return Err(DbError::new(
            400,
            "mongodb: expected a connection from db connect \"mongodb\"",
        ));
    };
    f(&pool_res)
}

#[no_mangle]
pub extern "C" fn mongodb_command(db: i64, cmd_json_ptr: i64) -> i64 {
    rt::guard("mongodb_command", 0, || {
        let Some(cmd_json) = rt::arg_cstr_string(cmd_json_ptr) else {
            return rt::new_string("");
        };
        let res = with_mongo_pool(db, |pool_res| {
            let mut cmd = parse_command_template(&cmd_json, &DbParams::empty())?;
            let db_name = pool_res
                .as_ref()
                .map(|p| p.cfg.db.clone())
                .unwrap_or_else(|_| "admin".to_string());
            ensure_db_field(&mut cmd, &db_name);
            let reply = run_checked_command(pool_res, &cmd)?;
            Ok(doc_to_json_string(&reply))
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

#[no_mangle]
pub extern "C" fn mongodb_find_json(db: i64, coll_ptr: i64, filter_ptr: i64) -> i64 {
    rt::guard("mongodb_find_json", 0, || {
        let Some(coll) = rt::arg_cstr_string(coll_ptr) else {
            return rt::new_string("[]");
        };
        let Some(filter_json) = rt::arg_cstr_string(filter_ptr) else {
            return rt::new_string("[]");
        };
        let res = with_mongo_pool(db, |pool_res| {
            let filter_src = if filter_json.trim().is_empty() {
                "{}"
            } else {
                &filter_json
            };
            let filter = parse_command_template(filter_src, &DbParams::empty())?;
            let mut cmd: BsonDoc = vec![
                ("find".to_string(), BsonValue::String(coll)),
                ("filter".to_string(), BsonValue::Document(filter)),
            ];
            let (_rep, cursor_docs) = drain_cursor_docs(pool_res, &mut cmd)?;
            let docs = cursor_docs.unwrap_or_default();
            let arr = Value::Array(
                docs.into_iter()
                    .map(|d| bson_to_json(&BsonValue::Document(d)))
                    .collect(),
            );
            Ok(serde_json::to_string(&arr).unwrap_or_else(|_| "[]".to_string()))
        });
        match res {
            Ok(json) => {
                rt::clear_error();
                rt::new_string(&json)
            }
            Err(e) => {
                rt::set_error(e.code, &e.msg);
                rt::new_string("[]")
            }
        }
    })
}

#[no_mangle]
pub extern "C" fn mongodb_insert_one(db: i64, coll_ptr: i64, doc_ptr: i64) -> i64 {
    rt::guard("mongodb_insert_one", 0, || {
        let Some(coll) = rt::arg_cstr_string(coll_ptr) else {
            return 0;
        };
        let Some(doc_json) = rt::arg_cstr_string(doc_ptr) else {
            return 0;
        };
        let res = with_mongo_pool(db, |pool_res| {
            let doc = parse_command_template(&doc_json, &DbParams::empty())?;
            let db_name = pool_res
                .as_ref()
                .map(|p| p.cfg.db.clone())
                .unwrap_or_else(|_| "admin".to_string());
            let cmd: BsonDoc = vec![
                ("insert".to_string(), BsonValue::String(coll)),
                (
                    "documents".to_string(),
                    BsonValue::Array(vec![BsonValue::Document(doc)]),
                ),
                ("$db".to_string(), BsonValue::String(db_name)),
            ];
            let reply = run_checked_command(pool_res, &cmd)?;
            Ok(doc_get_i64(&reply, "n").unwrap_or(1))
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
pub extern "C" fn mongodb_update_many(
    db: i64,
    coll_ptr: i64,
    filter_ptr: i64,
    update_ptr: i64,
) -> i64 {
    rt::guard("mongodb_update_many", 0, || {
        let Some(coll) = rt::arg_cstr_string(coll_ptr) else {
            return 0;
        };
        let Some(filter_json) = rt::arg_cstr_string(filter_ptr) else {
            return 0;
        };
        let Some(update_json) = rt::arg_cstr_string(update_ptr) else {
            return 0;
        };
        let res = with_mongo_pool(db, |pool_res| {
            let filter = parse_command_template(&filter_json, &DbParams::empty())?;
            let update = parse_command_template(&update_json, &DbParams::empty())?;
            let db_name = pool_res
                .as_ref()
                .map(|p| p.cfg.db.clone())
                .unwrap_or_else(|_| "admin".to_string());
            let spec: BsonDoc = vec![
                ("q".to_string(), BsonValue::Document(filter)),
                ("u".to_string(), BsonValue::Document(update)),
                ("multi".to_string(), BsonValue::Bool(true)),
            ];
            let cmd: BsonDoc = vec![
                ("update".to_string(), BsonValue::String(coll)),
                (
                    "updates".to_string(),
                    BsonValue::Array(vec![BsonValue::Document(spec)]),
                ),
                ("$db".to_string(), BsonValue::String(db_name)),
            ];
            let reply = run_checked_command(pool_res, &cmd)?;
            Ok(doc_get_i64(&reply, "nModified")
                .or_else(|| doc_get_i64(&reply, "n"))
                .unwrap_or(0))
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
pub extern "C" fn mongodb_delete_many(db: i64, coll_ptr: i64, filter_ptr: i64) -> i64 {
    rt::guard("mongodb_delete_many", 0, || {
        let Some(coll) = rt::arg_cstr_string(coll_ptr) else {
            return 0;
        };
        let Some(filter_json) = rt::arg_cstr_string(filter_ptr) else {
            return 0;
        };
        let res = with_mongo_pool(db, |pool_res| {
            let filter = parse_command_template(&filter_json, &DbParams::empty())?;
            let db_name = pool_res
                .as_ref()
                .map(|p| p.cfg.db.clone())
                .unwrap_or_else(|_| "admin".to_string());
            let spec: BsonDoc = vec![
                ("q".to_string(), BsonValue::Document(filter)),
                ("limit".to_string(), BsonValue::Int32(0)),
            ];
            let cmd: BsonDoc = vec![
                ("delete".to_string(), BsonValue::String(coll)),
                (
                    "deletes".to_string(),
                    BsonValue::Array(vec![BsonValue::Document(spec)]),
                ),
                ("$db".to_string(), BsonValue::String(db_name)),
            ];
            let reply = run_checked_command(pool_res, &cmd)?;
            Ok(doc_get_i64(&reply, "n").unwrap_or(0))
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
pub extern "C" fn mongodb_ping(db: i64) -> i64 {
    rt::guard("mongodb_ping", 0, || {
        let res = with_mongo_pool(db, |pool_res| {
            let cmd: BsonDoc = vec![
                ("ping".to_string(), BsonValue::Int32(1)),
                ("$db".to_string(), BsonValue::String("admin".to_string())),
            ];
            run_checked_command(pool_res, &cmd)?;
            Ok(1i64)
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
pub extern "C" fn mongodb_stats(db: i64) -> i64 {
    rt::guard("mongodb_stats", 0, || {
        let res = with_mongo_pool(db, |pool_res| {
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
    use super::bson::{decode_doc, doc_get, doc_to_json_string, encode_doc, parse_command_template, BsonDoc, BsonValue};
    use super::config::{map_mongo_code, parse_mongo_url};
    use super::wire::{read_op_msg, scram_client_proof, scram_salted_password, scram_server_signature, write_op_msg};
    use base64::engine::general_purpose::STANDARD as B64;
    use base64::Engine;
    use llm_db::DbParams;
    use llm_rt_sys as rt;
    use std::net::TcpListener;
    use std::thread;

    #[test]
    fn url_parsing_and_error_mapping() {
        let cfg = parse_mongo_url(
            "mongodb://app:s3%2Fret@[::1]:27018/ledger?tls=true&authSource=admin&connectTimeoutMS=4500",
        )
        .unwrap();
        assert_eq!(cfg.host, "::1");
        assert_eq!(cfg.port, 27018);
        assert_eq!(cfg.username, "app");
        assert_eq!(cfg.password, "s3/ret");
        assert_eq!(cfg.db, "ledger");
        assert_eq!(cfg.auth_source, "admin");
        assert!(cfg.tls);
        assert!(!cfg.tls_allow_invalid_certs);
        assert_eq!(cfg.connect_timeout_ms, Some(4500));

        assert_eq!(map_mongo_code(11000), 409);
        assert_eq!(map_mongo_code(13), 403);
        assert_eq!(map_mongo_code(18), 401);
        assert_eq!(map_mongo_code(26), 404);
        assert_eq!(map_mongo_code(50), 504);
        assert_eq!(map_mongo_code(2), 400);
        assert_eq!(map_mongo_code(10107), 503);
    }

    #[test]
    fn bson_roundtrip_and_malformed_bounds() {
        let doc: BsonDoc = vec![
            ("name".into(), BsonValue::String("alice".into())),
            ("age".into(), BsonValue::Int32(31)),
            ("big".into(), BsonValue::Int64(9_000_000_001)),
            ("score".into(), BsonValue::Double(12.5)),
            ("ok".into(), BsonValue::Bool(true)),
            ("raw".into(), BsonValue::Binary(0, vec![0x00, 0xFF, 0x42])),
            ("oid".into(), BsonValue::ObjectId([1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12])),
            ("tags".into(), BsonValue::Array(vec![BsonValue::String("a".into()), BsonValue::Null])),
        ];
        let encoded = encode_doc(&doc).unwrap();
        let (decoded, used) = decode_doc(&encoded).unwrap();
        assert_eq!(used, encoded.len());
        assert_eq!(decoded, doc);

        let j = doc_to_json_string(&decoded);
        assert!(j.contains("\"oid\":\"0102030405060708090a0b0c\""));

        // Malformed lengths must fail cleanly without panicking.
        assert!(decode_doc(&[1, 0, 0, 0, 0]).is_err());
        assert!(decode_doc(&[20, 0, 0, 0, 0x02, b'a', 0]).is_err());
    }

    #[test]
    fn structured_param_binding_blocks_operator_injection() {
        // Build an SoA row with malicious JSON operator string `"{\"$ne\": null}"` in col 0.
        let malicious = rt::new_string("{\"$ne\": null}");
        let mut soa = rt::SoaBuilder::new(&[rt::SOA_COL_STR], 1).unwrap();
        soa.set(0, 0, malicious as std::ffi::c_long);
        let inst = soa.finish() as i64;
        let _guard = rt::RtVal::from_raw(inst);

        let params = DbParams::from_soa(inst);
        let cmd = parse_command_template(
            "{\"find\": \"users\", \"filter\": {\"token\": ?}}",
            &params,
        )
        .unwrap();
        let Some(BsonValue::Document(filter)) = doc_get(&cmd, "filter") else {
            panic!("missing filter");
        };
        assert_eq!(
            doc_get(filter, "token"),
            Some(&BsonValue::String("{\"$ne\": null}".to_string()))
        );

        let err = parse_command_template("{\"$__llm_param__\": 0}", &DbParams::empty()).unwrap_err();
        assert_eq!(err.code, 400);
    }

    #[test]
    fn scram_sha256_rfc7677_vectors() {
        // RFC 7677 Section 3 test vector
        let salt = B64.decode("W22ZaJ0SNY7soEsUEjb6gQ==").unwrap();
        let salted = scram_salted_password("pencil", &salt, 4096).unwrap();
        let auth_msg = concat!(
            "n=user,r=rOprNGfwEbeRWgbNEkqO,",
            "r=rOprNGfwEbeRWgbNEkqO%hvYDpWUa2RaTCAfuxFIlj)hNlF$k0,s=W22ZaJ0SNY7soEsUEjb6gQ==,i=4096,",
            "c=biws,r=rOprNGfwEbeRWgbNEkqO%hvYDpWUa2RaTCAfuxFIlj)hNlF$k0"
        );
        let proof = scram_client_proof(&salted, auth_msg.as_bytes()).unwrap();
        assert_eq!(
            B64.encode(proof),
            "dHzbZapWIk4jUhN+Ute9ytag9zjfMHgsqmmiz7AndVQ="
        );
        let srv_sig = scram_server_signature(&salted, auth_msg.as_bytes()).unwrap();
        assert_eq!(
            B64.encode(srv_sig),
            "6rriTRBi23WpRR/wtup+mMhUZUn/dB5nLTJRsjl95G4="
        );
    }

    #[test]
    fn op_msg_roundtrip_loopback() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let t = thread::spawn(move || {
            let (mut srv, _) = listener.accept().unwrap();
            let doc = read_op_msg(&mut srv, 0).unwrap();
            assert_eq!(doc_get(&doc, "ping"), Some(&BsonValue::Int32(1)));
            // Echo a valid OP_MSG reply referencing req_id 9
            let rep: BsonDoc = vec![("ok".into(), BsonValue::Double(1.0))];
            let body = encode_doc(&rep).unwrap();
            let msg_len = (16 + 5 + body.len()) as i32;
            let mut out = Vec::new();
            out.extend_from_slice(&msg_len.to_le_bytes());
            out.extend_from_slice(&1i32.to_le_bytes());
            out.extend_from_slice(&9i32.to_le_bytes()); // responseTo = 9
            out.extend_from_slice(&2013i32.to_le_bytes());
            out.extend_from_slice(&0u32.to_le_bytes());
            out.push(0x00);
            out.extend_from_slice(&body);
            std::io::Write::write_all(&mut srv, &out).unwrap();
        });

        let mut client = std::net::TcpStream::connect(addr).unwrap();
        let ping: BsonDoc = vec![("ping".into(), BsonValue::Int32(1))];
        write_op_msg(&mut client, 0, &ping).unwrap();
        let rep = read_op_msg(&mut client, 9).unwrap();
        assert_eq!(doc_get(&rep, "ok"), Some(&BsonValue::Double(1.0)));
        t.join().unwrap();
    }
}
