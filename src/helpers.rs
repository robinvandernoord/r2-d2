use std::future::Future;
use std::path::PathBuf;
use std::str::FromStr;

use pyo3::exceptions::PyRuntimeError;
use pyo3::{IntoPy, PyAny, PyErr, PyObject, PyResult, Python};
use tabled::settings as table;
use tabled::settings::object::{Columns, Rows};
use tabled::{Table, Tabled};

/// ASCII to Integer
pub fn atoi(ascii: &str) -> i64 {
    i64::from_str(ascii).unwrap_or_default()
}

/// String to Integer
#[allow(clippy::needless_pass_by_value)]
pub fn stoi(ascii: String) -> i64 {
    atoi(&ascii)
}

/// ASCII Option to Integer
pub fn aotoi(ascii_option: Option<&str>) -> i64 {
    atoi(ascii_option.unwrap_or_default())
}

/// String Option to Integer
pub fn sotoi(ascii_option: Option<String>) -> i64 {
    stoi(ascii_option.unwrap_or_default())
}

pub fn print_table<T: Tabled>(rows: &Vec<T>) {
    let table_config = table::Settings::default()
        .with(table::Style::rounded())
        // .with(table::Padding::new(2, 2, 1, 1))
        ;
    let mut table = Table::new(rows);
    table.with(table_config);
    table.modify(Columns::last(), table::Alignment::right());
    table.with(table::themes::Colorization::exact(
        [table::Color::BG_BRIGHT_BLACK],
        Rows::last(),
    ));

    println!("{table}");
}

pub trait ResultToString<T, E> {
    fn map_err_to_string(self) -> Result<T, String>;
}

impl<T, E: std::error::Error> ResultToString<T, E> for Result<T, E> {
    fn map_err_to_string(self) -> Result<T, String> {
        self.map_err(|e| e.to_string())
    }
}

// https://users.rust-lang.org/t/is-there-a-simple-way-to-give-a-default-string-if-the-string-variable-is-empty/100411

pub trait StringExt {
    fn or(
        self,
        dflt: &str,
    ) -> String;
}

impl<S: Into<String>> StringExt for S {
    fn or(
        self,
        dflt: &str,
    ) -> String {
        // Re-use a `String`s capacity, maybe
        let mut s = self.into();
        if s.is_empty() {
            s.push_str(dflt);
        }
        s
    }
}

pub trait PathToString {
    fn to_string(self) -> String;
}

impl PathToString for PathBuf {
    fn to_string(self) -> String {
        self.into_os_string().into_string().unwrap_or_default()
    }
}

pub fn future_pyresult_to_py<
    T: IntoPy<PyObject> + Send + 'static,
    E: Into<PyErr> + Send + 'static,
>(
    py: Python<'_>,
    future: impl Future<Output = Result<T, E>> + Send + 'static,
) -> PyResult<&'_ PyAny> {
    pyo3_asyncio::tokio::future_into_py(py, async move {
        match future.await {
            Ok(obj) => Python::with_gil(|py| Ok(obj.into_py(py))),
            Err(exc) => Python::with_gil(|_py| Err(exc.into())),
        }
    })
}

pub trait IntoPythonError<T> {
    fn to_python_error(
        self,
        hint: &str,
    ) -> PyResult<T>;
}

pub trait UnwrapIntoPythonError<T> {
    fn unwrap_or_raise(self) -> PyResult<T>;
}

impl<T> IntoPythonError<T> for Result<T, String> {
    fn to_python_error(
        self,
        _: &str,
    ) -> PyResult<T> {
        self.map_err(PyRuntimeError::new_err)
    }
}

impl<T> IntoPythonError<T> for anyhow::Result<T> {
    fn to_python_error(
        self,
        _: &str,
    ) -> PyResult<T> {
        self.map_err(|e| PyRuntimeError::new_err(e.to_string()))
    }
}

impl<T> UnwrapIntoPythonError<T> for Result<T, String> {
    fn unwrap_or_raise(self) -> PyResult<T> {
        self.map_err(PyRuntimeError::new_err)
    }
}

pub fn fmt_error(e: &anyhow::Error) -> String {
    format!("{e:?}")
}

impl<T> UnwrapIntoPythonError<T> for anyhow::Result<T> {
    fn unwrap_or_raise(self) -> PyResult<T> {
        self.map_err(|e| PyRuntimeError::new_err(fmt_error(&e)))
    }
}

#[derive(Clone, Copy)]
pub struct MaskOptions {
    show_head: usize,
    show_tail: usize,
    mask: &'static str,
}

impl Default for MaskOptions {
    fn default() -> Self {
        Self {
            show_head: 4,
            show_tail: 4,
            mask: "***",
        }
    }
}

pub fn mask_secret_with_options<S: AsRef<str>>(
    existing: S,
    opts: MaskOptions,
) -> String {
    let existing = existing.as_ref();
    if existing.is_empty() {
        return String::new();
    }
    let len = existing.chars().count();
    if len <= opts.show_head + opts.show_tail {
        return opts.mask.to_string();
    }
    let head: String = existing.chars().take(opts.show_head).collect();
    let tail: String = existing
        .chars()
        .rev()
        .take(opts.show_tail)
        .collect::<Vec<_>>()
        .into_iter()
        .rev()
        .collect();
    format!("{}{}{}", head, opts.mask, tail)
}

pub fn mask_secret<S: AsRef<str>>(existing: S) -> String {
    mask_secret_with_options(existing, Default::default())
}

/// Run blocking (rustic) code on tokio's blocking thread pool, so the async workers stay free.
pub async fn run_blocking<T: Send + 'static>(
    task: impl FnOnce() -> anyhow::Result<T> + Send + 'static
) -> anyhow::Result<T> {
    tokio::task::spawn_blocking(task)
        .await
        .map_err(|err| anyhow::anyhow!("Background task failed: {err}"))?
}

/// Format a number of bytes for humans, e.g. `1.50 MB`.
pub fn human_bytes(bytes: u64) -> String {
    let byte = byte_unit::Byte::from_u64(bytes).get_appropriate_unit(byte_unit::UnitType::Decimal);

    format!("{byte:#.2}")
}
