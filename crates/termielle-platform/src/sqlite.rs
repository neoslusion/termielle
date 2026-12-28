//! Read-only SQLite access using Windows' built-in `winsqlite3.dll`.

use std::ffi::{CStr, CString, c_char, c_int, c_void};
use std::path::Path;
use std::ptr::{null, null_mut};

#[link(name = "winsqlite3", kind = "raw-dylib")]
unsafe extern "system" {
    fn sqlite3_open_v2(
        path: *const c_char,
        db: *mut *mut c_void,
        flags: c_int,
        vfs: *const c_char,
    ) -> c_int;
    fn sqlite3_close(db: *mut c_void) -> c_int;
    fn sqlite3_prepare_v2(
        db: *mut c_void,
        sql: *const c_char,
        len: c_int,
        st: *mut *mut c_void,
        tail: *mut *const c_char,
    ) -> c_int;
    fn sqlite3_bind_int64(st: *mut c_void, i: c_int, v: i64) -> c_int;
    fn sqlite3_step(st: *mut c_void) -> c_int;
    fn sqlite3_column_count(st: *mut c_void) -> c_int;
    fn sqlite3_column_blob(st: *mut c_void, i: c_int) -> *const c_void;
    fn sqlite3_column_bytes(st: *mut c_void, i: c_int) -> c_int;
    fn sqlite3_finalize(st: *mut c_void) -> c_int;
}

const SQLITE_OPEN_READONLY: c_int = 1;
const SQLITE_ROW: c_int = 100;
const SQLITE_DONE: c_int = 101;

/// Short-lived read-only SQLite handle.
pub struct Db(*mut c_void);

impl Db {
    pub fn open(path: &Path) -> Option<Self> {
        let path = CString::new(path.to_string_lossy().as_bytes()).ok()?;
        let mut db = Self(null_mut());
        let ok =
            unsafe { sqlite3_open_v2(path.as_ptr(), &mut db.0, SQLITE_OPEN_READONLY, null()) } == 0;
        ok.then_some(db)
    }

    /// Runs `sql` with `arg` bound to `?1`, returning every column as UTF-8 text.
    /// Returns `None` if preparing or stepping fails.
    pub fn rows(&self, sql: &CStr, arg: i64) -> Option<Vec<Vec<String>>> {
        let mut st = null_mut();
        let mut out = Vec::new();
        unsafe {
            if sqlite3_prepare_v2(self.0, sql.as_ptr(), -1, &mut st, null_mut()) != 0 {
                return None;
            }
            let _ = sqlite3_bind_int64(st, 1, arg);
            let end = loop {
                match sqlite3_step(st) {
                    SQLITE_ROW => {
                        let cols = sqlite3_column_count(st);
                        out.push((0..cols).map(|i| col_text(st, i)).collect());
                    }
                    other => break other,
                }
            };
            let _ = sqlite3_finalize(st);
            (end == SQLITE_DONE).then_some(out)
        }
    }
}

impl Drop for Db {
    fn drop(&mut self) {
        if !self.0.is_null() {
            unsafe {
                let _ = sqlite3_close(self.0);
            }
        }
    }
}

unsafe fn col_text(st: *mut c_void, i: c_int) -> String {
    let (p, n) = unsafe {
        (
            sqlite3_column_blob(st, i).cast::<u8>(),
            sqlite3_column_bytes(st, i),
        )
    };
    if p.is_null() || n <= 0 {
        return String::new();
    }
    let bytes = unsafe { std::slice::from_raw_parts(p, n as usize) };
    String::from_utf8_lossy(bytes).into_owned()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn values_come_as_text() {
        let db = Db::open(Path::new(":memory:")).unwrap();
        assert_eq!(
            db.rows(
                c"SELECT 'hello', ?1 + 1, NULL UNION ALL SELECT x'41', 2.5, ''",
                41
            )
            .unwrap(),
            [["hello", "42", ""], ["A", "2.5", ""]]
        );
        assert!(db.rows(c"SELECT x FROM nothing", 0).is_none());
        assert!(Db::open(Path::new(r"C:\no\such.db")).is_none());
    }
}
