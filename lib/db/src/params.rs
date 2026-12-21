use llm_rt_sys as rt;
use std::any::Any;
use std::marker::PhantomData;
use std::sync::Arc;

use crate::llm_db_is_null;

#[derive(Debug, Clone)]
pub struct DbError {
    pub code: i32,
    pub msg: String,
}

impl DbError {
    pub fn new(code: i32, msg: impl Into<String>) -> Self {
        DbError { code, msg: msg.into() }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DbParam {
    Null,
    Int(i64),
    Text(String),
    Bytes(Vec<u8>),
}

pub struct DbParams<'a>(DbParamsInner<'a>);

enum DbParamsInner<'a> {
    Absent,
    Empty,
    Soa { view: rt::SoaView, row: usize },
    _Marker(PhantomData<&'a ()>),
}

impl<'a> DbParams<'a> {
    pub fn empty() -> Self {
        DbParams(DbParamsInner::Empty)
    }

    pub fn from_soa(params_soa: i64) -> Self {
        // SAFETY: `params_soa` is either 0 or a live `RT_TYPE_SOA` instance.
        match unsafe { rt::SoaView::from_raw(params_soa) } {
            Some(view) => DbParams(DbParamsInner::Soa { view, row: 0 }),
            None => DbParams(DbParamsInner::Absent),
        }
    }

    pub fn from_soa_row(view: rt::SoaView, row: usize) -> Self {
        DbParams(DbParamsInner::Soa { view, row })
    }

    pub fn is_absent(&self) -> bool {
        matches!(self.0, DbParamsInner::Absent)
    }

    pub fn row_count(&self) -> usize {
        match self.0 {
            DbParamsInner::Absent | DbParamsInner::Empty => 0,
            DbParamsInner::Soa { view, .. } => view.len(),
            DbParamsInner::_Marker(_) => 0,
        }
    }

    pub fn col_count(&self) -> usize {
        match self.0 {
            DbParamsInner::Absent | DbParamsInner::Empty => 0,
            DbParamsInner::Soa { view, .. } => view.nfields(),
            DbParamsInner::_Marker(_) => 0,
        }
    }

    pub fn col_type(&self, col: usize) -> u8 {
        match self.0 {
            DbParamsInner::Soa { view, .. } if col < view.nfields() => view.col_type(col),
            _ => rt::SOA_COL_INT,
        }
    }

    pub fn get(&self, i: usize) -> DbParam {
        let DbParamsInner::Soa { view, row } = self.0 else {
            return DbParam::Int(0);
        };
        if i >= view.nfields() || row >= view.len() {
            return DbParam::Int(0);
        }
        // SAFETY: `i < view.nfields()` and `row < view.len()`.
        let v = unsafe { view.cell(i, row) };
        if llm_db_is_null(v) != 0 {
            return DbParam::Null;
        }
        match view.col_type(i) {
            rt::SOA_COL_BYTES => {
                if v == 0 {
                    DbParam::Null
                } else {
                    rt::arg_bytes_vec(v as i64)
                        .map(DbParam::Bytes)
                        .unwrap_or(DbParam::Null)
                }
            }
            rt::SOA_COL_STR => {
                if v == 0 {
                    DbParam::Null
                } else {
                    rt::with_arg_cstr_bytes(v as i64, |b| {
                        String::from_utf8_lossy(b).into_owned()
                    })
                    .map(DbParam::Text)
                    .unwrap_or(DbParam::Null)
                }
            }
            _ => DbParam::Int(v as i64),
        }
    }
}

pub trait DbConn: Send + Sync + Any {
    fn query(&self, sql: &str, fields_csv: &str, params: &DbParams<'_>) -> Result<i64, DbError>;
    fn exec(&self, sql: &str, params: &DbParams<'_>) -> Result<i64, DbError>;
    fn as_any(&self) -> &dyn Any;
}

pub trait DbDriver: Send + Sync {
    fn name(&self) -> &'static str;
    fn connect(&self, conn_str: &str) -> Result<Arc<dyn DbConn>, DbError>;
}
