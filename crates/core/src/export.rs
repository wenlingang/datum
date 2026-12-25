//! 整表 / 整库导出:查询结果逐行写进文件,不把全部行先收进内存、也不经过界面。
//!
//! CSV / JSON / Markdown / SQL 的输出与 [`crate::grid`] 里一次性渲染的版本逐字节一致
//! (那些用于导出当前结果、复制);Excel 需要整份生成,行收在 Rust 侧再写(上限是 Excel 的行数上限)。

use crate::error::{AppError, AppResult, ErrorKind};
use crate::grid::Cell;
use crate::sql::{comment_text, Dialect};
use rust_i18n::t;
use std::io::{BufWriter, Write};
use std::path::{Path, PathBuf};

/// 导出格式(与界面的 ExportFormat 同名)。
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Format {
    Csv,
    Json,
    Markdown,
    Sql,
    Xlsx,
}

/// 逐行接收查询结果。驱动先给列名(每条语句一次),再逐行给。
pub trait RowSink: Send {
    fn columns(&mut self, columns: &[String]) -> AppResult<()>;
    fn row(&mut self, row: Vec<Cell>) -> AppResult<()>;
}

fn io_err(e: impl std::fmt::Display) -> AppError {
    AppError::new(ErrorKind::Query, t!("core.err.export_write_failed")).with_detail(e.to_string())
}

/// 删除时顺带删掉的临时文件(导出中途出错、提前返回时不留垃圾)。
struct TempPath(PathBuf);

impl Drop for TempPath {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.0);
    }
}

/// 导出先写进目标同目录下的临时文件,写完才改名替换目标:导出失败时已有文件原样保留,
/// 不会被清空或删掉。覆盖已有文件时沿用它的权限;只读文件照旧拒绝覆盖;目标是符号链接时
/// 替换它指向的文件(与直接写入时一致),链接本身不动。
struct PartFile {
    tmp: TempPath,
    dest: PathBuf,
}

impl PartFile {
    fn create(dest: &Path) -> AppResult<(Self, std::fs::File)> {
        let existing = std::fs::metadata(dest).ok();
        if existing.as_ref().is_some_and(|m| m.permissions().readonly()) {
            return Err(io_err(std::io::Error::from(std::io::ErrorKind::PermissionDenied)));
        }
        let dest = match existing {
            Some(_) => std::fs::canonicalize(dest).map_err(io_err)?,
            None => dest.to_path_buf(),
        };
        // 临时名不拼原文件名:原名很长时加上后缀会超出文件名长度上限
        let tmp = dest.with_file_name(format!(".datum-{}.part", uuid::Uuid::new_v4().simple()));
        let file = std::fs::OpenOptions::new().write(true).create_new(true).open(&tmp).map_err(io_err)?;
        let tmp = TempPath(tmp);
        if let Some(meta) = existing {
            let _ = file.set_permissions(meta.permissions());
        }
        Ok((PartFile { tmp, dest }, file))
    }

    /// 写完的内容替换目标。调用前要先关掉临时文件的句柄(Windows 上打开着的文件不能改名)。
    fn commit(self) -> AppResult<()> {
        std::fs::rename(&self.tmp.0, &self.dest).map_err(io_err)
    }
}

/// 刷出缓冲并关闭文件。
fn close(out: BufWriter<std::fs::File>) -> AppResult<()> {
    let file = out.into_inner().map_err(|e| io_err(e.error()))?;
    file.sync_all().map_err(io_err)
}

/// 把一张表(一条查询)的结果按格式写进文件。
pub struct FileSink {
    out: BufWriter<std::fs::File>,
    format: Format,
    table: String,
    dialect: Dialect,
    columns: Vec<String>,
    json_keys: Vec<String>,
    rows: u64,
    /// Excel:行收在这里,结束时整份写出
    xlsx_rows: Vec<Vec<Cell>>,
    part: PartFile,
}

impl FileSink {
    pub fn create(path: &Path, format: Format, table: &str, dialect: Dialect) -> AppResult<Self> {
        let (part, file) = PartFile::create(path)?;
        Ok(FileSink {
            out: BufWriter::with_capacity(256 * 1024, file),
            format,
            table: table.to_string(),
            dialect,
            columns: vec![],
            json_keys: vec![],
            rows: 0,
            xlsx_rows: vec![],
            part,
        })
    }

    pub fn rows(&self) -> u64 {
        self.rows
    }

    /// 写完结尾并落盘。
    pub fn finish(mut self) -> AppResult<u64> {
        match self.format {
            Format::Json => {
                // 列名阶段已写了 "["(没有列名时什么也没写)
                let tail: &[u8] = match (self.json_keys.is_empty() && self.columns.is_empty(), self.rows) {
                    (true, _) => b"[]",
                    (false, 0) => b"]",
                    _ => b"\n]",
                };
                self.out.write_all(tail).map_err(io_err)?;
            }
            Format::Xlsx => {
                let refs: Vec<&Vec<Cell>> = self.xlsx_rows.iter().collect();
                let bytes = crate::grid::to_xlsx(&self.table, &self.columns, &refs)
                    .map_err(|e| AppError::new(ErrorKind::Query, e))?;
                self.out.write_all(&bytes).map_err(io_err)?;
            }
            Format::Csv | Format::Markdown | Format::Sql => {}
        }
        let FileSink { out, part, rows, .. } = self;
        close(out)?;
        part.commit()?;
        Ok(rows)
    }

    /// 出错时丢掉写了一半的临时文件,目标文件(若已存在)不动。
    pub fn abandon(self) {
        drop(self);
    }

    fn write(&mut self, s: &str) -> AppResult<()> {
        self.out.write_all(s.as_bytes()).map_err(io_err)
    }
}

fn csv_field(v: &str) -> String {
    if v.contains([',', '"', '\n', '\r']) {
        format!("\"{}\"", v.replace('"', "\"\""))
    } else {
        v.to_string()
    }
}

fn md_field(v: &str) -> String {
    v.replace('|', "\\|").replace("\r\n", " ").replace('\n', " ")
}

impl RowSink for FileSink {
    fn columns(&mut self, columns: &[String]) -> AppResult<()> {
        self.columns = columns.to_vec();
        match self.format {
            Format::Csv => {
                let head = columns.iter().map(|c| csv_field(c)).collect::<Vec<_>>().join(",");
                self.write(&head)?;
            }
            Format::Markdown => {
                let head = columns.iter().map(|c| md_field(c)).collect::<Vec<_>>().join(" | ");
                let rule = columns.iter().map(|_| "---").collect::<Vec<_>>().join(" | ");
                self.write(&format!("| {head} |\n| {rule} |"))?;
            }
            Format::Json => {
                self.json_keys = crate::grid::unique_keys(columns);
                self.write("[")?;
            }
            Format::Sql | Format::Xlsx => {}
        }
        Ok(())
    }

    fn row(&mut self, row: Vec<Cell>) -> AppResult<()> {
        let first = self.rows == 0;
        self.rows += 1;
        match self.format {
            Format::Csv => {
                let line = row.iter().map(|c| csv_field(c.as_deref().unwrap_or(""))).collect::<Vec<_>>().join(",");
                self.write("\r\n")?;
                self.write(&line)
            }
            Format::Markdown => {
                let line = row.iter().map(|c| md_field(c.as_deref().unwrap_or(""))).collect::<Vec<_>>().join(" | ");
                self.write(&format!("\n| {line} |"))
            }
            Format::Json => {
                let obj = crate::grid::json_object(&self.json_keys, &row);
                let pretty = serde_json::to_string_pretty(&obj).map_err(io_err)?;
                // 与 to_string_pretty(数组) 的缩进一致:元素整体再缩进两格
                let indented = pretty.lines().map(|l| format!("  {l}")).collect::<Vec<_>>().join("\n");
                self.write(if first { "\n" } else { ",\n" })?;
                self.write(&indented)
            }
            Format::Sql => {
                let stmt = crate::sql::build::build_insert_row(&self.table, &self.columns, &row, self.dialect);
                if !first {
                    self.write("\n")?;
                }
                self.write(&stmt)
            }
            Format::Xlsx => {
                if self.xlsx_rows.len() >= crate::grid::XLSX_MAX_ROWS {
                    return Err(AppError::new(
                        ErrorKind::Query,
                        t!("core.err.xlsx_too_many_rows", max = crate::grid::XLSX_MAX_ROWS),
                    ));
                }
                self.xlsx_rows.push(row);
                Ok(())
            }
        }
    }
}

/// 整库导出成一个 SQL 文件:每张表一段注释(行数或失败原因)+ 逐行 INSERT,表之间空一行。
/// 与以前整份拼字符串的版本输出一致。
pub struct DatabaseSink {
    out: BufWriter<std::fs::File>,
    dialect: Dialect,
    table: String,
    columns: Vec<String>,
    /// 当前表的 INSERT 先写进临时文件:注释里的行数要等整张表读完才知道
    body: BufWriter<std::fs::File>,
    body_path: TempPath,
    rows: u64,
    tables_written: usize,
    part: PartFile,
}

impl DatabaseSink {
    pub fn create(path: &Path, dialect: Dialect) -> AppResult<Self> {
        let (part, file) = PartFile::create(path)?;
        let out = BufWriter::with_capacity(256 * 1024, file);
        let body_path = TempPath(part.tmp.0.with_extension("body"));
        let body = BufWriter::with_capacity(256 * 1024, std::fs::File::create(&body_path.0).map_err(io_err)?);
        Ok(DatabaseSink { out, dialect, table: String::new(), columns: vec![], body, body_path, rows: 0, tables_written: 0, part })
    }

    /// 开始一张表。
    pub fn begin_table(&mut self, table: &str) -> AppResult<()> {
        self.table = table.to_string();
        self.columns.clear();
        self.rows = 0;
        let f = std::fs::File::create(&self.body_path.0).map_err(io_err)?;
        self.body = BufWriter::with_capacity(256 * 1024, f);
        Ok(())
    }

    fn separator(&mut self) -> AppResult<()> {
        if self.tables_written > 0 {
            self.out.write_all(b"\n\n").map_err(io_err)?;
        }
        self.tables_written += 1;
        Ok(())
    }

    /// 表读完:写注释(行数)与暂存的 INSERT。
    pub fn end_table(&mut self) -> AppResult<()> {
        self.body.flush().map_err(io_err)?;
        self.separator()?;
        let head = format!("-- {}", comment_text(&t!("core.export.table_rows", table = self.table, count = self.rows)));
        self.out.write_all(head.as_bytes()).map_err(io_err)?;
        if self.rows > 0 {
            self.out.write_all(b"\n\n").map_err(io_err)?;
            let mut f = std::fs::File::open(&self.body_path.0).map_err(io_err)?;
            std::io::copy(&mut f, &mut self.out).map_err(io_err)?;
        }
        Ok(())
    }

    /// 表读失败:写一段失败说明(已暂存的行丢弃)。
    pub fn failed_table(&mut self, error: &str) -> AppResult<()> {
        self.separator()?;
        let line = format!("-- {}", comment_text(&t!("core.export.table_failed", table = self.table, error = error)));
        self.out.write_all(line.as_bytes()).map_err(io_err)
    }

    pub fn finish(self) -> AppResult<()> {
        let DatabaseSink { out, body, body_path, part, .. } = self;
        drop(body);
        drop(body_path);
        close(out)?;
        part.commit()
    }
}

impl RowSink for DatabaseSink {
    fn columns(&mut self, columns: &[String]) -> AppResult<()> {
        self.columns = columns.to_vec();
        Ok(())
    }

    fn row(&mut self, row: Vec<Cell>) -> AppResult<()> {
        if self.rows > 0 {
            self.body.write_all(b"\n").map_err(io_err)?;
        }
        self.rows += 1;
        let stmt = crate::sql::build::build_insert_row(&self.table, &self.columns, &row, self.dialect);
        self.body.write_all(stmt.as_bytes()).map_err(io_err)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tmp_dir() -> PathBuf {
        let dir = std::env::temp_dir().join(format!("datum-export-{}", uuid::Uuid::new_v4().simple()));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn entries(dir: &Path) -> Vec<String> {
        let mut v: Vec<String> =
            std::fs::read_dir(dir).unwrap().map(|e| e.unwrap().file_name().to_string_lossy().into_owned()).collect();
        v.sort();
        v
    }

    #[test]
    fn failed_export_keeps_existing_file() {
        let dir = tmp_dir();
        let path = dir.join("out.csv");
        std::fs::write(&path, "old").unwrap();
        let mut sink = FileSink::create(&path, Format::Csv, "t", Dialect::Sqlite).unwrap();
        sink.columns(&["a".into()]).unwrap();
        sink.row(vec![Some("1".into())]).unwrap();
        sink.abandon();
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "old");
        assert_eq!(entries(&dir), vec!["out.csv"]);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn finished_export_replaces_file_and_keeps_permissions() {
        let dir = tmp_dir();
        let path = dir.join("out.csv");
        std::fs::write(&path, "old").unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600)).unwrap();
        }
        let mut sink = FileSink::create(&path, Format::Csv, "t", Dialect::Sqlite).unwrap();
        sink.columns(&["a".into()]).unwrap();
        sink.row(vec![Some("1".into())]).unwrap();
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "old", "写完之前不动目标文件");
        assert_eq!(sink.finish().unwrap(), 1);
        assert!(std::fs::read_to_string(&path).unwrap().contains('1'));
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(std::fs::metadata(&path).unwrap().permissions().mode() & 0o777, 0o600);
        }
        assert_eq!(entries(&dir), vec!["out.csv"]);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn database_export_commits_only_on_finish() {
        let dir = tmp_dir();
        let path = dir.join("db.sql");
        std::fs::write(&path, "old").unwrap();
        {
            let mut sink = DatabaseSink::create(&path, Dialect::Sqlite).unwrap();
            sink.begin_table("t").unwrap();
            sink.columns(&["a".into()]).unwrap();
            sink.row(vec![Some("1".into())]).unwrap();
            sink.end_table().unwrap();
            // 中途出错提前返回:sink 被丢弃
        }
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "old");
        assert_eq!(entries(&dir), vec!["db.sql"]);

        let mut sink = DatabaseSink::create(&path, Dialect::Sqlite).unwrap();
        sink.begin_table("t").unwrap();
        sink.columns(&["a".into()]).unwrap();
        sink.row(vec![Some("1".into())]).unwrap();
        sink.end_table().unwrap();
        sink.finish().unwrap();
        let out = std::fs::read_to_string(&path).unwrap();
        assert!(out.contains("INSERT INTO"), "{out}");
        assert_eq!(entries(&dir), vec!["db.sql"]);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn read_only_target_is_refused_and_symlink_target_is_written_through() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tmp_dir();
        let ro = dir.join("ro.csv");
        std::fs::write(&ro, "old").unwrap();
        std::fs::set_permissions(&ro, std::fs::Permissions::from_mode(0o444)).unwrap();
        assert!(FileSink::create(&ro, Format::Csv, "t", Dialect::Sqlite).is_err());
        assert_eq!(std::fs::read_to_string(&ro).unwrap(), "old");

        let real = dir.join("real.csv");
        std::fs::write(&real, "old").unwrap();
        let link = dir.join("link.csv");
        std::os::unix::fs::symlink(&real, &link).unwrap();
        let mut sink = FileSink::create(&link, Format::Csv, "t", Dialect::Sqlite).unwrap();
        sink.columns(&["a".into()]).unwrap();
        sink.finish().unwrap();
        assert!(std::fs::symlink_metadata(&link).unwrap().file_type().is_symlink());
        assert_ne!(std::fs::read_to_string(&real).unwrap(), "old");
        assert_eq!(entries(&dir), vec!["link.csv", "real.csv", "ro.csv"]);
        std::fs::set_permissions(&ro, std::fs::Permissions::from_mode(0o644)).unwrap();
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
