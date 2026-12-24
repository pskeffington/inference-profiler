use std::ffi::{c_char, c_double, c_int, c_void, CStr, CString};
use std::path::Path;
use std::ptr;
use std::rc::Rc;
use std::slice;

use crate::error::ProfilerError;

const STATUS_OK: c_int = 0;
const STATUS_ROW: c_int = 100;
const STATUS_DONE: c_int = 101;
const OPEN_READWRITE: c_int = 0x2;
const OPEN_CREATE: c_int = 0x4;
const TYPE_INTEGER: c_int = 1;
const TYPE_FLOAT: c_int = 2;
const TYPE_TEXT: c_int = 3;
const TYPE_NULL: c_int = 5;
const BUSY_TIMEOUT_MS: c_int = 5_000;

type Destructor = Option<unsafe extern "C" fn(*mut c_void)>;
type RowCallback =
    Option<unsafe extern "C" fn(*mut c_void, c_int, *mut *mut c_char, *mut *mut c_char) -> c_int>;

#[repr(C)]
struct RawConnection {
    _private: [u8; 0],
}

#[repr(C)]
struct RawStatement {
    _private: [u8; 0],
}

#[link(name = "sqlite3")]
extern "C" {
    fn sqlite3_open_v2(
        path: *const c_char,
        connection: *mut *mut RawConnection,
        flags: c_int,
        vfs: *const c_char,
    ) -> c_int;
    fn sqlite3_close_v2(connection: *mut RawConnection) -> c_int;
    fn sqlite3_busy_timeout(connection: *mut RawConnection, milliseconds: c_int) -> c_int;
    fn sqlite3_errmsg(connection: *mut RawConnection) -> *const c_char;
    fn sqlite3_exec(
        connection: *mut RawConnection,
        sql: *const c_char,
        callback: RowCallback,
        context: *mut c_void,
        message: *mut *mut c_char,
    ) -> c_int;
    fn sqlite3_prepare_v2(
        connection: *mut RawConnection,
        sql: *const c_char,
        length: c_int,
        statement: *mut *mut RawStatement,
        tail: *mut *const c_char,
    ) -> c_int;
    fn sqlite3_step(statement: *mut RawStatement) -> c_int;
    fn sqlite3_finalize(statement: *mut RawStatement) -> c_int;
    fn sqlite3_bind_null(statement: *mut RawStatement, index: c_int) -> c_int;
    fn sqlite3_bind_int64(statement: *mut RawStatement, index: c_int, value: i64) -> c_int;
    fn sqlite3_bind_double(statement: *mut RawStatement, index: c_int, value: c_double) -> c_int;
    fn sqlite3_bind_text(
        statement: *mut RawStatement,
        index: c_int,
        value: *const c_char,
        length: c_int,
        destructor: Destructor,
    ) -> c_int;
    fn sqlite3_column_count(statement: *mut RawStatement) -> c_int;
    fn sqlite3_column_name(statement: *mut RawStatement, index: c_int) -> *const c_char;
    fn sqlite3_column_type(statement: *mut RawStatement, index: c_int) -> c_int;
    fn sqlite3_column_int64(statement: *mut RawStatement, index: c_int) -> i64;
    fn sqlite3_column_double(statement: *mut RawStatement, index: c_int) -> c_double;
    fn sqlite3_column_text(statement: *mut RawStatement, index: c_int) -> *const u8;
    fn sqlite3_column_bytes(statement: *mut RawStatement, index: c_int) -> c_int;
    fn sqlite3_last_insert_rowid(connection: *mut RawConnection) -> i64;
}

#[derive(Clone, Debug, PartialEq)]
pub enum SqlValue {
    Null,
    Integer(i64),
    Real(f64),
    Text(String),
}

impl From<i64> for SqlValue {
    fn from(value: i64) -> Self {
        SqlValue::Integer(value)
    }
}

impl From<u32> for SqlValue {
    fn from(value: u32) -> Self {
        SqlValue::Integer(i64::from(value))
    }
}

impl From<u16> for SqlValue {
    fn from(value: u16) -> Self {
        SqlValue::Integer(i64::from(value))
    }
}

impl From<u64> for SqlValue {
    fn from(value: u64) -> Self {
        SqlValue::Integer(i64::try_from(value).unwrap_or(i64::MAX))
    }
}

impl From<bool> for SqlValue {
    fn from(value: bool) -> Self {
        SqlValue::Integer(i64::from(value))
    }
}

impl From<f64> for SqlValue {
    fn from(value: f64) -> Self {
        SqlValue::Real(value)
    }
}

impl From<&str> for SqlValue {
    fn from(value: &str) -> Self {
        SqlValue::Text(value.to_string())
    }
}

impl From<String> for SqlValue {
    fn from(value: String) -> Self {
        SqlValue::Text(value)
    }
}

impl<T: Into<SqlValue>> From<Option<T>> for SqlValue {
    fn from(value: Option<T>) -> Self {
        match value {
            Some(inner) => inner.into(),
            None => SqlValue::Null,
        }
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct Row {
    names: Rc<Vec<String>>,
    values: Vec<SqlValue>,
}

impl Row {
    pub fn optional_integer(&self, column: &str) -> Result<Option<i64>, ProfilerError> {
        match self.value(column)? {
            SqlValue::Null => Ok(None),
            SqlValue::Integer(value) => Ok(Some(*value)),
            _ => Err(mismatch(column)),
        }
    }

    pub fn optional_real(&self, column: &str) -> Result<Option<f64>, ProfilerError> {
        match self.value(column)? {
            SqlValue::Null => Ok(None),
            SqlValue::Real(value) => Ok(Some(*value)),
            SqlValue::Integer(value) => Ok(Some(*value as f64)),
            SqlValue::Text(_) => Err(mismatch(column)),
        }
    }

    pub fn optional_text(&self, column: &str) -> Result<Option<String>, ProfilerError> {
        match self.value(column)? {
            SqlValue::Null => Ok(None),
            SqlValue::Text(value) => Ok(Some(value.to_string())),
            _ => Err(mismatch(column)),
        }
    }

    pub fn optional_unsigned(&self, column: &str) -> Result<Option<u64>, ProfilerError> {
        match self.optional_integer(column)? {
            Some(value) => match u64::try_from(value) {
                Ok(unsigned) => Ok(Some(unsigned)),
                Err(_) => Err(mismatch(column)),
            },
            None => Ok(None),
        }
    }

    pub fn integer(&self, column: &str) -> Result<i64, ProfilerError> {
        self.optional_integer(column)?
            .ok_or_else(|| mismatch(column))
    }

    pub fn unsigned(&self, column: &str) -> Result<u64, ProfilerError> {
        self.optional_unsigned(column)?
            .ok_or_else(|| mismatch(column))
    }

    pub fn count(&self, column: &str) -> Result<u32, ProfilerError> {
        u32::try_from(self.integer(column)?).map_err(|_| mismatch(column))
    }

    pub fn flag(&self, column: &str) -> Result<bool, ProfilerError> {
        Ok(self.integer(column)? != 0)
    }

    pub fn real(&self, column: &str) -> Result<f64, ProfilerError> {
        self.optional_real(column)?.ok_or_else(|| mismatch(column))
    }

    pub fn text(&self, column: &str) -> Result<String, ProfilerError> {
        self.optional_text(column)?.ok_or_else(|| mismatch(column))
    }

    pub fn choice<T>(
        &self,
        column: &str,
        parse: fn(&str) -> Option<T>,
    ) -> Result<T, ProfilerError> {
        parse(&self.text(column)?).ok_or_else(|| mismatch(column))
    }

    fn value(&self, column: &str) -> Result<&SqlValue, ProfilerError> {
        self.names
            .iter()
            .position(|name| name == column)
            .and_then(|index| self.values.get(index))
            .ok_or_else(|| ProfilerError::Database(format!("column {column} is absent")))
    }
}

#[derive(Debug)]
pub struct Connection {
    raw: *mut RawConnection,
}

impl Connection {
    pub fn open(path: &Path, create: bool) -> Result<Self, ProfilerError> {
        let Some(text) = path.to_str() else {
            return Err(database("database path is not UTF-8"));
        };
        let location = terminated(text)?;
        let flags = if create {
            OPEN_READWRITE | OPEN_CREATE
        } else {
            OPEN_READWRITE
        };
        let mut raw: *mut RawConnection = ptr::null_mut();
        let status = unsafe { sqlite3_open_v2(location.as_ptr(), &mut raw, flags, ptr::null()) };
        if raw.is_null() {
            return Err(database("SQLite could not allocate a connection"));
        }
        let connection = Connection { raw };
        connection.check(status)?;
        connection.check(unsafe { sqlite3_busy_timeout(raw, BUSY_TIMEOUT_MS) })?;
        connection.execute_batch("PRAGMA foreign_keys = ON;")?;
        Ok(connection)
    }

    pub fn execute_batch(&self, sql: &str) -> Result<(), ProfilerError> {
        let script = terminated(sql)?;
        let status = unsafe {
            sqlite3_exec(
                self.raw,
                script.as_ptr(),
                None,
                ptr::null_mut(),
                ptr::null_mut(),
            )
        };
        self.check(status)
    }

    pub fn execute(&self, sql: &str, parameters: &[SqlValue]) -> Result<(), ProfilerError> {
        self.query(sql, parameters).map(|_| ())
    }

    pub fn query(&self, sql: &str, parameters: &[SqlValue]) -> Result<Vec<Row>, ProfilerError> {
        let statement = Statement::prepare(self, sql, parameters)?;
        let names = Rc::new(statement.column_names());
        let mut rows = Vec::new();
        while statement.step()? {
            rows.push(Row {
                names: Rc::clone(&names),
                values: statement.values()?,
            });
        }
        Ok(rows)
    }

    pub fn insert(
        &self,
        table: &str,
        columns: Vec<(&str, SqlValue)>,
    ) -> Result<i64, ProfilerError> {
        let names: Vec<&str> = columns.iter().map(|(name, _)| *name).collect();
        let placeholders = vec!["?"; columns.len()].join(", ");
        let sql = format!(
            "INSERT INTO {table} ({}) VALUES ({placeholders})",
            names.join(", ")
        );
        let values: Vec<SqlValue> = columns.into_iter().map(|(_, value)| value).collect();
        self.execute(&sql, &values)?;
        Ok(unsafe { sqlite3_last_insert_rowid(self.raw) })
    }

    pub fn transaction<T, F>(&self, work: F) -> Result<T, ProfilerError>
    where
        F: FnOnce(&Connection) -> Result<T, ProfilerError>,
    {
        self.execute_batch("BEGIN IMMEDIATE;")?;
        match work(self) {
            Ok(value) => {
                self.execute_batch("COMMIT;")?;
                Ok(value)
            }
            Err(error) => match self.execute_batch("ROLLBACK;") {
                Ok(()) => Err(error),
                Err(rollback) => Err(ProfilerError::Database(format!(
                    "{error}; rollback failed: {rollback}"
                ))),
            },
        }
    }

    fn check(&self, status: c_int) -> Result<(), ProfilerError> {
        if status == STATUS_OK {
            Ok(())
        } else {
            Err(self.failure())
        }
    }

    fn failure(&self) -> ProfilerError {
        let message = unsafe { copied_text(sqlite3_errmsg(self.raw)) };
        ProfilerError::Database(message)
    }
}

impl Drop for Connection {
    fn drop(&mut self) {
        unsafe {
            sqlite3_close_v2(self.raw);
        }
    }
}

struct Statement<'a> {
    connection: &'a Connection,
    raw: *mut RawStatement,
}

impl<'a> Statement<'a> {
    fn prepare(
        connection: &'a Connection,
        sql: &str,
        parameters: &'a [SqlValue],
    ) -> Result<Self, ProfilerError> {
        let source = terminated(sql)?;
        let mut raw: *mut RawStatement = ptr::null_mut();
        connection.check(unsafe {
            sqlite3_prepare_v2(
                connection.raw,
                source.as_ptr(),
                -1,
                &mut raw,
                ptr::null_mut(),
            )
        })?;
        if raw.is_null() {
            return Err(database("SQL text contains no statement"));
        }
        let statement = Statement { connection, raw };
        for (index, parameter) in (1..).zip(parameters) {
            statement.bind(index, parameter)?;
        }
        Ok(statement)
    }

    fn bind(&self, index: c_int, parameter: &'a SqlValue) -> Result<(), ProfilerError> {
        let status = match parameter {
            SqlValue::Null => unsafe { sqlite3_bind_null(self.raw, index) },
            SqlValue::Integer(value) => unsafe { sqlite3_bind_int64(self.raw, index, *value) },
            SqlValue::Real(value) => unsafe { sqlite3_bind_double(self.raw, index, *value) },
            SqlValue::Text(value) => {
                let Ok(length) = c_int::try_from(value.len()) else {
                    return Err(database("bound text is too long"));
                };
                unsafe {
                    sqlite3_bind_text(self.raw, index, value.as_ptr().cast(), length, None)
                }
            }
        };
        self.connection.check(status)
    }

    fn step(&self) -> Result<bool, ProfilerError> {
        match unsafe { sqlite3_step(self.raw) } {
            STATUS_ROW => Ok(true),
            STATUS_DONE => Ok(false),
            _ => Err(self.connection.failure()),
        }
    }

    fn column_names(&self) -> Vec<String> {
        let count = unsafe { sqlite3_column_count(self.raw) };
        (0..count)
            .map(|index| unsafe { copied_text(sqlite3_column_name(self.raw, index)) })
            .collect()
    }

    fn values(&self) -> Result<Vec<SqlValue>, ProfilerError> {
        let count = unsafe { sqlite3_column_count(self.raw) };
        (0..count).map(|index| self.column(index)).collect()
    }

    fn column(&self, index: c_int) -> Result<SqlValue, ProfilerError> {
        match unsafe { sqlite3_column_type(self.raw, index) } {
            TYPE_NULL => Ok(SqlValue::Null),
            TYPE_INTEGER => Ok(SqlValue::Integer(unsafe {
                sqlite3_column_int64(self.raw, index)
            })),
            TYPE_FLOAT => Ok(SqlValue::Real(unsafe {
                sqlite3_column_double(self.raw, index)
            })),
            TYPE_TEXT => {
                let start = unsafe { sqlite3_column_text(self.raw, index) };
                let length = unsafe { sqlite3_column_bytes(self.raw, index) } as usize;
                if start.is_null() {
                    return Err(database("SQLite could not materialize a text value"));
                }
                let bytes = unsafe { slice::from_raw_parts(start, length) };
                Ok(SqlValue::Text(String::from_utf8_lossy(bytes).to_string()))
            }
            _ => Err(database("binary columns are not supported")),
        }
    }
}

impl Drop for Statement<'_> {
    fn drop(&mut self) {
        unsafe {
            sqlite3_finalize(self.raw);
        }
    }
}

unsafe fn copied_text(pointer: *const c_char) -> String {
    if pointer.is_null() {
        return String::new();
    }
    let text = unsafe { CStr::from_ptr(pointer) };
    text.to_string_lossy().to_string()
}

fn terminated(text: &str) -> Result<CString, ProfilerError> {
    CString::new(text).map_err(|_| database("text contains an interior NUL byte"))
}

fn mismatch(column: &str) -> ProfilerError {
    ProfilerError::Database(format!("column {column} has an unexpected value"))
}

fn database(detail: &str) -> ProfilerError {
    ProfilerError::Database(detail.to_string())
}
