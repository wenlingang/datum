//! 跨库数据迁移:把若干张表(结构 + 数据)从一个关系库复制到另一个(SQLite / MySQL / PostgreSQL 任意方向,
//! 含同种数据库之间)。
//!
//! 两步走:[`plan`] 只读两边的结构,给出每张表的目标建表语句、列类型映射(可逐列改)、提示与整段预览 SQL;
//! [`Jobs::start`](run::Jobs::start) 按同一份选项重新规划后在后台执行,界面轮询进度、可随时取消。
//!
//! 安全:源库始终走只读会话;目标库是 staging / prod 时必须带上界面确认过的 `confirmed`,
//! prod 上不允许「删除重建」;规划阶段对目标库也只读。

pub mod mapping;
pub mod read;
pub mod run;
pub mod session;
pub mod value;

use crate::commands::AppState;
use crate::core::connection::{Connection, DbKind, Env};
use crate::error::{AppError, AppResult, ErrorKind};
use crate::schema_diff::Fk;
use crate::sql::build::{ident, literal};
use crate::sql::{comment_text, Dialect};
use mapping::{is_integer_type, map_default, target_type, Ctx, DefaultOut, Ty, Warn};
use read::{SrcIndex, SrcTable};
use rust_i18n::t;
use serde::{Deserialize, Serialize};
use session::{Role, Session};
use std::collections::{BTreeMap, HashMap, HashSet};
use value::{conv_of, select_expr, Conv};

/// 目标表已存在 / 不存在时怎么办。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum Mode {
    /// 新建表,已存在则这张表报错
    Create,
    /// 不存在就新建,已存在就追加
    CreateOrAppend,
    /// 追加到已有的表(按列名对齐)
    Append,
    /// 删除后重建(prod 上禁止)
    Recreate,
}

fn default_mode() -> Mode {
    Mode::Create
}
fn yes() -> bool {
    true
}
fn default_batch() -> u32 {
    1000
}

/// 选中的一张表。
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TableChoice {
    pub source: String,
    /// 目标表名(空 = 与源表同名)
    #[serde(default)]
    pub target: Option<String>,
    /// 这张表单独的模式(空 = 用整体模式)
    #[serde(default)]
    pub mode: Option<Mode>,
    /// 列名 → 改写的目标类型
    #[serde(default)]
    pub types: BTreeMap<String, String>,
}

/// 一次迁移的选项(界面原样传来;规划与执行都用它)。
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Options {
    pub source_id: String,
    pub target_id: String,
    pub tables: Vec<TableChoice>,
    #[serde(default = "default_mode")]
    pub mode: Mode,
    #[serde(default = "yes")]
    pub include_indexes: bool,
    #[serde(default = "yes")]
    pub include_foreign_keys: bool,
    #[serde(default = "default_batch")]
    pub batch_size: u32,
    /// 出错即停;否则跳过这张表继续
    #[serde(default = "yes")]
    pub stop_on_error: bool,
    /// 界面已确认写入 staging / prod(含删除重建的二次确认)
    #[serde(default)]
    pub confirmed: bool,
}

/// 这张表实际要做的事。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub enum Action {
    Create,
    Append,
    Recreate,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ColumnPlan {
    pub name: String,
    /// 目标表里的列名(追加时取已有表的写法)
    pub target_name: String,
    pub source_type: String,
    /// 实际使用的目标类型(含手动改写)
    pub target_type: String,
    /// 自动映射出的类型
    pub mapped_type: String,
    pub not_null: bool,
    pub auto_inc: bool,
    pub default: Option<String>,
    /// 追加模式下目标表里没有这一列,不复制
    pub skipped: bool,
    /// 源列的转换方式(也用于源端按主键翻页)
    #[serde(skip)]
    pub conv: Option<Conv>,
    /// 写入目标时的转换方式:追加到已有表时按目标列的类型定;None 时同 `conv`
    #[serde(skip)]
    pub write_conv: Option<Conv>,
    #[serde(skip)]
    pub select: String,
    #[serde(skip)]
    pub check: Option<String>,
    #[serde(skip)]
    pub on_update: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct TablePlan {
    pub source: String,
    pub target: String,
    pub action: Action,
    pub target_exists: bool,
    pub columns: Vec<ColumnPlan>,
    pub pk: Vec<String>,
    /// 这张表要执行的结构语句(删表 / 建表 / 索引),预览用
    pub create_sql: String,
    pub warnings: Vec<String>,
    pub skipped_columns: Vec<String>,
    pub est_rows: Option<u64>,
    /// 规划时就知道做不了(已存在、不存在、目标就是源表本身)
    pub error: Option<String>,
    #[serde(skip)]
    pub(crate) ddl: Ddl,
    #[serde(skip)]
    pub(crate) has_rowid: bool,
}

/// 一张表的结构语句,按执行顺序分开放。
#[derive(Debug, Clone, Default)]
pub(crate) struct Ddl {
    pub drop: Option<String>,
    pub create: Option<String>,
    /// MySQL 删除重建已有的表:先建这张临时表写数据,写完再删旧表、改名换上(DDL 不能回滚,
    /// 这样复制失败或取消时旧表原样保留)。(临时表名, 建临时表的语句)
    pub staging: Option<(String, String)>,
    pub indexes: Vec<String>,
    /// 复制完后把自增序列 / AUTO_INCREMENT 拨到 max + 1 的列
    pub serial_cols: Vec<String>,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct FkPlan {
    /// 引用方的目标表
    pub table: String,
    pub sql: String,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct TransferPlan {
    pub source_kind: DbKind,
    pub target_kind: DbKind,
    pub target_env: Env,
    /// 按外键依赖排好的顺序(被引用的表在前)
    pub tables: Vec<TablePlan>,
    pub foreign_keys: Vec<FkPlan>,
    /// 整段预览脚本(目标库上要执行的结构语句;数据复制以注释标出)
    pub sql: String,
    /// 有表要删除重建
    pub destructive: bool,
    /// 源和目标是同一个库
    pub same_db: bool,
    /// 目标是 staging / prod:执行前要确认
    pub needs_confirm: bool,
    /// 不允许执行的原因(prod 上删除重建)
    pub blocked: Option<String>,
}

fn load_conn(state: &AppState, id: &str) -> AppResult<Connection> {
    crate::core::repository::ConnectionRepo::new(&state.config_dir)
        .load()?
        .into_iter()
        .find(|c| c.id == id)
        .ok_or_else(|| AppError::new(ErrorKind::NotFound, t!("core.err.connection_not_found")))
}

fn dialect_of(c: &Connection) -> AppResult<Dialect> {
    Dialect::from_kind(&c.kind).ok_or_else(|| AppError::new(ErrorKind::Connection, t!("core.err.redis_unsupported")))
}

/// 两个连接是不是同一个库(同库内复制时,目标表名不能与源表相同)。
fn same_database(a: &Connection, b: &Connection) -> bool {
    if a.id == b.id {
        return true;
    }
    if a.kind != b.kind {
        return false;
    }
    match a.kind {
        DbKind::Sqlite => {
            let canon = |p: &Option<String>| p.as_deref().and_then(|p| std::fs::canonicalize(p).ok());
            canon(&a.file_path).is_some() && canon(&a.file_path) == canon(&b.file_path)
        }
        _ => host_key(&a.host) == host_key(&b.host) && a.port == b.port && a.database == b.database && a.ssh.is_none() == b.ssh.is_none(),
    }
}

/// 主机名比较用:本机的几种写法当成同一个(localhost 与 127.0.0.1 连的是同一个库,删除重建会删到源表)。
fn host_key(host: &str) -> String {
    let h = host.trim().trim_start_matches('[').trim_end_matches(']').to_ascii_lowercase();
    match h.as_str() {
        "localhost" | "127.0.0.1" | "::1" | "" => "localhost".into(),
        _ => h,
    }
}

/// 外键依赖排序:被引用的表排在前面;有环时剩下的按原顺序接在后面(外键反正最后才加)。
pub fn order_by_dependencies(tables: &[String], fks: &BTreeMap<String, Vec<Fk>>) -> Vec<String> {
    let set: HashSet<&str> = tables.iter().map(String::as_str).collect();
    let mut deps: HashMap<&str, HashSet<&str>> = HashMap::new();
    for t in tables {
        let parents = fks
            .get(t)
            .map(|l| {
                l.iter()
                    .map(|f| f.ref_table.as_str())
                    .filter(|r| *r != t.as_str() && set.contains(r))
                    .collect::<HashSet<_>>()
            })
            .unwrap_or_default();
        deps.insert(t.as_str(), parents);
    }
    let mut done: Vec<String> = vec![];
    let mut placed: HashSet<&str> = HashSet::new();
    loop {
        let next = tables
            .iter()
            .find(|t| !placed.contains(t.as_str()) && deps[t.as_str()].iter().all(|p| placed.contains(p)));
        match next {
            Some(t) => {
                placed.insert(t.as_str());
                done.push(t.clone());
            }
            None => break,
        }
    }
    done.extend(tables.iter().filter(|t| !placed.contains(t.as_str())).cloned());
    done
}

/// 改了表名时,索引 / 外键名跟着改,免得与源表的同名对象撞车(PG 的索引名、MySQL 的外键名库内唯一)。
fn renamed(name: &str, source: &str, target: &str, d: Dialect) -> String {
    let out = if source == target {
        name.to_string()
    } else if name.contains(source) {
        name.replacen(source, target, 1)
    } else {
        format!("{target}_{name}")
    };
    let max = if d == Dialect::Pg { 63 } else { 64 };
    out.chars().take(max).collect()
}

/// MySQL 删除重建时写数据用的临时表名(标识符最长 64 个字符)。
fn staging_name(target: &str) -> String {
    const SUFFIX: &str = "__datum_new";
    let head: String = target.chars().take(64 - SUFFIX.len()).collect();
    format!("{head}{SUFFIX}")
}

fn blobby_for_mysql_index(target_type: &str) -> bool {
    let l = target_type.to_ascii_lowercase();
    l.contains("text") || l.contains("blob")
}

/// 一列的定义(建表语句里的一行)。
fn column_def(d: Dialect, c: &ColumnPlan, pk: &[String], rowid_alias: bool) -> String {
    let mut s = format!("{} {}", ident(&c.target_name, d), c.target_type);
    if d == Dialect::Sqlite && rowid_alias {
        return format!("{} INTEGER PRIMARY KEY", ident(&c.target_name, d));
    }
    let integer = is_integer_type(&c.target_type);
    if d == Dialect::Pg && c.auto_inc && integer {
        s.push_str(" GENERATED BY DEFAULT AS IDENTITY");
    }
    if c.not_null || (c.auto_inc && integer) {
        s.push_str(" NOT NULL");
    }
    if let Some(def) = &c.default {
        s.push_str(" DEFAULT ");
        s.push_str(def);
    }
    if let Some(u) = &c.on_update {
        s.push_str(" ON UPDATE ");
        s.push_str(u);
    }
    if d == Dialect::Mysql && c.auto_inc && integer && pk.first() == Some(&c.name) {
        s.push_str(" AUTO_INCREMENT");
    }
    if let Some(chk) = &c.check {
        s.push(' ');
        s.push_str(chk);
    }
    s
}

/// 建表语句。SQLite 不能事后加外键,外键直接写进建表语句(复制时不开外键检查)。
fn create_sql(d: Dialect, src: Dialect, table: &str, cols: &[ColumnPlan], pk: &[String], inline_fks: &[Fk]) -> String {
    let rowid_col = (d == Dialect::Sqlite && pk.len() == 1)
        .then(|| cols.iter().find(|c| c.name == pk[0] && c.auto_inc && is_integer_type(&c.target_type)))
        .flatten()
        .map(|c| c.name.clone());
    let mut lines: Vec<String> = cols
        .iter()
        .map(|c| format!("  {}", column_def(d, c, pk, rowid_col.as_deref() == Some(c.name.as_str()))))
        .collect();
    let target_of = |n: &str| cols.iter().find(|c| c.name == n).map(|c| c.target_name.clone()).unwrap_or_else(|| n.to_string());
    if !pk.is_empty() && rowid_col.is_none() {
        let k = pk.iter().map(|p| ident(&target_of(p), d)).collect::<Vec<_>>().join(", ");
        lines.push(format!("  PRIMARY KEY ({k})"));
    }
    for fk in inline_fks {
        let cols_sql = |v: &[String]| v.iter().map(|c| ident(c, d)).collect::<Vec<_>>().join(", ");
        let mut line = format!("  FOREIGN KEY ({}) REFERENCES {}", cols_sql(&fk.columns), ident(&fk.ref_table, d));
        if !fk.ref_columns.is_empty() {
            line.push_str(&format!(" ({})", cols_sql(&fk.ref_columns)));
        }
        for (what, act) in [("DELETE", &fk.on_delete), ("UPDATE", &fk.on_update)] {
            if crate::schema_diff::fk_action(act).is_some() && act != "NO ACTION" {
                line.push_str(&format!(" ON {what} {act}"));
            }
        }
        lines.push(line);
    }
    let suffix = if d == Dialect::Mysql && src != Dialect::Mysql { " DEFAULT CHARSET=utf8mb4" } else { "" };
    format!("CREATE TABLE {} (\n{}\n){suffix}", ident(table, d), lines.join(",\n"))
}

/// 复制完后把自增拨到 max + 1(PG;MySQL 要先查出 max,见 run.rs)。
pub(crate) fn pg_serial_reset(table: &str, column: &str) -> String {
    let t = ident(table, Dialect::Pg);
    let c = ident(column, Dialect::Pg);
    format!(
        "SELECT setval(pg_get_serial_sequence({}, {}), COALESCE(MAX({c}), 0) + 1, false) FROM {t}",
        literal(&t, Dialect::Pg),
        literal(column, Dialect::Pg)
    )
}

/// 一张表的列规划。
fn plan_columns(src: Dialect, d: Dialect, table: &SrcTable, choice: &TableChoice, warns: &mut Vec<Warn>) -> Vec<ColumnPlan> {
    table
        .columns
        .iter()
        .map(|c| {
            let ctx = Ctx { in_pk: table.pk.contains(&c.name) };
            let (mapped, ty, warn) = target_type(src, d, c, ctx);
            let target_type = choice.types.get(&c.name).map(|s| s.trim()).filter(|s| !s.is_empty()).map(String::from);
            let overridden = target_type.as_ref().is_some_and(|t| *t != mapped);
            if let Some(w) = warn.filter(|_| !overridden) {
                warns.push(w);
            }
            let tt = target_type.unwrap_or_else(|| mapped.clone());
            let default = if c.auto_inc {
                None
            } else {
                match map_default(c.default.as_deref(), src, &ty, d, &tt) {
                    DefaultOut::None => None,
                    DefaultOut::Sql(s) => Some(s),
                    DefaultOut::Dropped(raw) => {
                        warns.push(Warn::DefaultDropped { column: c.name.clone(), default: raw });
                        None
                    }
                }
            };
            let on_update = match (&c.on_update, src == Dialect::Mysql && d == Dialect::Mysql) {
                (Some(u), true) => Some(u.clone()),
                (Some(_), false) => {
                    warns.push(Warn::OnUpdateDropped { column: c.name.clone() });
                    None
                }
                _ => None,
            };
            let check = match (&ty, d) {
                (Ty::Enum(values), Dialect::Pg | Dialect::Sqlite) if !values.is_empty() && !overridden => Some(format!(
                    "CHECK ({} IN ({}))",
                    ident(&c.name, d),
                    values.iter().map(|v| literal(v, d)).collect::<Vec<_>>().join(", ")
                )),
                _ => None,
            };
            ColumnPlan {
                name: c.name.clone(),
                target_name: c.name.clone(),
                source_type: c.raw_type.clone(),
                target_type: tt,
                mapped_type: mapped,
                not_null: c.not_null,
                auto_inc: c.auto_inc,
                default,
                skipped: false,
                conv: Some(conv_of(&ty)),
                write_conv: None,
                select: select_expr(src, d, c, &ty),
                check,
                on_update,
            }
        })
        .collect()
}

fn index_sql(d: Dialect, table: &str, idx: &SrcIndex, name: &str, cols: &[ColumnPlan], warns: &mut Vec<Warn>) -> Option<String> {
    let mut parts = vec![];
    for col in &idx.columns {
        let c = cols.iter().find(|c| &c.name == col)?;
        let mut part = ident(&c.target_name, d);
        if d == Dialect::Mysql {
            let l = c.target_type.to_ascii_lowercase();
            if l.contains("json") || l.contains("geometry") {
                warns.push(Warn::IndexSkipped { index: idx.name.clone() });
                return None;
            }
            if blobby_for_mysql_index(&c.target_type) {
                part.push_str("(191)");
                warns.push(Warn::IndexPrefix { index: idx.name.clone(), column: c.name.clone() });
            }
        }
        parts.push(part);
    }
    Some(format!(
        "CREATE {}INDEX {} ON {} ({})",
        if idx.unique { "UNIQUE " } else { "" },
        ident(name, d),
        ident(table, d),
        parts.join(", ")
    ))
}

/// 规划:只读两边的结构,算出每张表的目标结构与预览脚本。
pub async fn plan(state: &AppState, opts: &Options) -> AppResult<TransferPlan> {
    let src_conn = load_conn(state, &opts.source_id)?;
    let dst_conn = load_conn(state, &opts.target_id)?;
    // 规划阶段目标库也只读
    let mut src = Session::open(state, &src_conn.kind, &src_conn.id, Role::Source).await?;
    let mut dst = Session::open(state, &dst_conn.kind, &dst_conn.id, Role::Source).await?;
    let result = plan_with(&mut src, &mut dst, &src_conn, &dst_conn, opts).await;
    src.close().await;
    dst.close().await;
    result
}

pub(crate) async fn plan_with(
    src: &mut Session,
    dst: &mut Session,
    src_conn: &Connection,
    dst_conn: &Connection,
    opts: &Options,
) -> AppResult<TransferPlan> {
    let sd = dialect_of(src_conn)?;
    let d = dialect_of(dst_conn)?;
    if opts.tables.is_empty() {
        return Err(AppError::new(ErrorKind::Query, t!("core.transfer.no_tables")));
    }
    let same_db = same_database(src_conn, dst_conn);
    let fks = read::read_fks(src).await?;
    let existing = read::list_tables(dst).await?;
    let exists = |name: &str| existing.iter().find(|e| e.eq_ignore_ascii_case(name)).cloned();

    let names: Vec<String> = opts.tables.iter().map(|c| c.source.clone()).collect();
    let ordered = order_by_dependencies(&names, &fks);
    let choice_of = |n: &str| opts.tables.iter().find(|c| c.source == n).cloned().unwrap_or_default();
    // 源表名 → 目标表名
    let target_names: HashMap<String, String> = opts
        .tables
        .iter()
        .map(|c| {
            let t = c.target.as_deref().map(str::trim).filter(|s| !s.is_empty()).unwrap_or(&c.source);
            (c.source.clone(), t.to_string())
        })
        .collect();

    // 先把选中的表都读出来:外键要用到被引表的主键(SQLite 引用隐式主键时外键里没写被引列)
    let mut read_tables: HashMap<String, Result<SrcTable, AppError>> = HashMap::new();
    for name in &ordered {
        read_tables.insert(name.clone(), read::read_table(src, name).await);
    }
    let pk_of = |n: &str| match read_tables.get(n) {
        Some(Ok(t)) => t.pk.clone(),
        _ => vec![],
    };

    let mut tables = vec![];
    let mut foreign_keys = vec![];
    // 已经有表占用的目标名(小写):两张表不能写进同一张目标表
    let mut claimed: HashSet<String> = HashSet::new();
    for name in &ordered {
        let choice = choice_of(name);
        let target = target_names[name].clone();
        let mode = choice.mode.unwrap_or(opts.mode);
        let src_table = match &read_tables[name] {
            Ok(t) => t.clone(),
            Err(e) => {
                tables.push(TablePlan {
                    source: name.clone(),
                    target,
                    action: Action::Create,
                    target_exists: false,
                    columns: vec![],
                    pk: vec![],
                    create_sql: String::new(),
                    warnings: vec![],
                    skipped_columns: vec![],
                    est_rows: None,
                    error: Some(e.display()),
                    ddl: Ddl::default(),
                    has_rowid: false,
                });
                continue;
            }
        };
        let mut warns: Vec<Warn> = src_table.warnings.clone();
        let existing_name = exists(&target);
        let target_exists = existing_name.is_some();
        let target = existing_name.clone().unwrap_or(target);
        let mut error = None;
        if same_db && target.eq_ignore_ascii_case(name) {
            error = Some(t!("core.transfer.same_table", table = name).to_string());
        } else if same_db && names.iter().any(|n| n.eq_ignore_ascii_case(&target)) {
            // 同库里写进另一张选中的源表:删除重建会在复制它之前就把它删掉
            error = Some(t!("core.transfer.target_is_source", table = &target).to_string());
        } else if !claimed.insert(target.to_lowercase()) {
            error = Some(t!("core.transfer.target_taken", table = &target).to_string());
        }
        let action = match (mode, target_exists) {
            (Mode::Create, true) => {
                error.get_or_insert_with(|| t!("core.transfer.target_exists", table = &target).to_string());
                Action::Create
            }
            (Mode::Create, false) | (Mode::CreateOrAppend, false) => Action::Create,
            (Mode::CreateOrAppend, true) | (Mode::Append, true) => Action::Append,
            (Mode::Append, false) => {
                error.get_or_insert_with(|| t!("core.transfer.target_missing", table = &target).to_string());
                Action::Append
            }
            (Mode::Recreate, _) => Action::Recreate,
        };
        let mut columns = plan_columns(sd, d, &src_table, &choice, &mut warns);
        let mut skipped_columns = vec![];
        let mut ddl = Ddl::default();
        if action == Action::Append && error.is_none() {
            let have = read::table_columns(dst, &target).await?;
            for c in columns.iter_mut() {
                match have.iter().find(|h| h.name.eq_ignore_ascii_case(&c.name)) {
                    Some(h) => {
                        c.target_name = h.name.clone();
                        // 值按目标列的类型写(如 MySQL tinyint(1) 读成布尔,追加进 PG integer 要写 1 / 0)
                        let dst_conv = conv_of(&mapping::logical(d, h));
                        c.write_conv = c.conv.map(|src| value::append_conv(src, dst_conv, d));
                    }
                    None => {
                        c.skipped = true;
                        skipped_columns.push(c.name.clone());
                    }
                }
            }
            if columns.iter().all(|c| c.skipped) {
                error = Some(t!("core.transfer.no_matching_columns", table = &target).to_string());
            }
            // PG 显式写入自增 / 标识列不会推进序列,追加后要推进,否则之后业务插入主键冲突。
            // 执行时先查这一列有没有序列,没有就跳过(见 run::reset_serial)。
            if d == Dialect::Pg {
                ddl.serial_cols = columns
                    .iter()
                    .filter(|c| !c.skipped && (c.auto_inc || src_table.pk.contains(&c.name)))
                    .map(|c| c.target_name.clone())
                    .collect();
            }
        }
        if action != Action::Append {
            if action == Action::Recreate && target_exists {
                ddl.drop = Some(format!("DROP TABLE IF EXISTS {}", ident(&target, d)));
            }
            // SQLite:外键写进建表语句
            let inline: Vec<Fk> = if d == Dialect::Sqlite && opts.include_foreign_keys {
                fk_targets(name, &fks, &target_names, &mut warns, pk_of)
            } else {
                vec![]
            };
            ddl.create = Some(create_sql(d, sd, &target, &columns, &src_table.pk, &inline));
            if d == Dialect::Mysql && ddl.drop.is_some() {
                let tmp = staging_name(&target);
                // 临时表名撞上目标库里已有的表或本次的另一张目标表:不能先删掉它
                if exists(&tmp).is_some() || target_names.values().any(|t| t.eq_ignore_ascii_case(&tmp)) {
                    error.get_or_insert_with(|| t!("core.transfer.staging_exists", table = &tmp).to_string());
                }
                ddl.staging = Some((tmp.clone(), create_sql(d, sd, &tmp, &columns, &src_table.pk, &inline)));
            }
            if opts.include_indexes {
                for idx in &src_table.indexes {
                    let iname = renamed(&idx.name, name, &target, d);
                    if let Some(sql) = index_sql(d, &target, idx, &iname, &columns, &mut warns) {
                        ddl.indexes.push(sql);
                    }
                }
            }
            ddl.serial_cols = columns
                .iter()
                .filter(|c| c.auto_inc && is_integer_type(&c.target_type) && d != Dialect::Sqlite)
                .map(|c| c.target_name.clone())
                .collect();
            if d != Dialect::Sqlite && opts.include_foreign_keys {
                for fk in fk_targets(name, &fks, &target_names, &mut warns, pk_of) {
                    let mut fk = fk;
                    fk.name = renamed(&fk.name, name, &target, d);
                    foreign_keys.push(FkPlan { table: target.clone(), sql: fk.add_sql(&target, d).trim_end_matches(';').to_string() });
                }
            }
        }
        let mut create_parts = vec![];
        if let Some(s) = &ddl.drop {
            create_parts.push(format!("{s};"));
        }
        if let Some(s) = &ddl.create {
            create_parts.push(format!("{s};"));
        }
        for s in &ddl.indexes {
            create_parts.push(format!("{s};"));
        }
        tables.push(TablePlan {
            source: name.clone(),
            target,
            action,
            target_exists,
            columns,
            pk: src_table.pk.clone(),
            create_sql: create_parts.join("\n\n"),
            warnings: dedup(warns.iter().map(Warn::message).collect()),
            skipped_columns,
            est_rows: src_table.est_rows,
            error,
            ddl,
            has_rowid: src_table.has_rowid,
        });
    }
    // 只给这次新建的表加外键;引用方或被引用方规划失败就不加
    let failed: HashSet<String> = tables.iter().filter(|t| t.error.is_some()).map(|t| t.target.clone()).collect();
    foreign_keys.retain(|f| !failed.contains(&f.table) && !failed.iter().any(|x| f.sql.contains(&format!("REFERENCES {}", ident(x, d)))));

    let destructive = tables.iter().any(|t| t.action == Action::Recreate && t.error.is_none());
    let blocked = (destructive && dst_conn.env == Env::Prod).then(|| t!("core.transfer.prod_recreate_blocked").to_string());
    let sql = preview_sql(src_conn, dst_conn, d, &tables, &foreign_keys);
    Ok(TransferPlan {
        source_kind: src_conn.kind,
        target_kind: dst_conn.kind,
        target_env: dst_conn.env,
        tables,
        foreign_keys,
        sql,
        destructive,
        same_db,
        needs_confirm: dst_conn.env != Env::Local,
        blocked,
    })
}

/// 本表引用了本次迁移里的哪些表:换成目标表名;引用了没选的表就跳过并提示。
/// SQLite 引用隐式主键时外键没写被引列:补上被引表的主键(MySQL 必须写明被引列)。
fn fk_targets(
    table: &str,
    fks: &BTreeMap<String, Vec<Fk>>,
    targets: &HashMap<String, String>,
    warns: &mut Vec<Warn>,
    pk_of: impl Fn(&str) -> Vec<String>,
) -> Vec<Fk> {
    let mut out = vec![];
    for fk in fks.get(table).into_iter().flatten() {
        let Some(ref_target) = targets.get(&fk.ref_table) else {
            warns.push(Warn::FkSkipped { name: fk.name.clone(), ref_table: fk.ref_table.clone() });
            continue;
        };
        let mut f = fk.clone();
        if f.ref_columns.is_empty() {
            f.ref_columns = pk_of(&fk.ref_table);
        }
        f.ref_table = ref_target.clone();
        out.push(f);
    }
    out
}

fn dedup(v: Vec<String>) -> Vec<String> {
    let mut seen = HashSet::new();
    v.into_iter().filter(|s| seen.insert(s.clone())).collect()
}

fn conn_label(c: &Connection) -> String {
    match c.kind {
        DbKind::Sqlite => format!("{} ({})", c.name, c.file_path.clone().unwrap_or_default()),
        _ => format!("{} / {}", c.name, c.database),
    }
}

/// 执行顺序。旧表在各自那张表的事务里才删,删表要引用方先删,
/// 所以有删除重建的表时倒着复制(外键最后才加,复制顺序不影响数据)。
pub(crate) fn exec_order(tables: &[TablePlan]) -> Vec<usize> {
    if tables.iter().any(|t| t.ddl.drop.is_some()) {
        (0..tables.len()).rev().collect()
    } else {
        (0..tables.len()).collect()
    }
}

/// 追加到 PG 已有表后推进序列:只在列真有序列、且表里最大值已追上序列时才动,不把序列往回拨。
pub(crate) fn pg_serial_bump(seq: &str, table: &str, column: &str) -> String {
    let c = ident(column, Dialect::Pg);
    let s = literal(seq, Dialect::Pg);
    format!(
        "SELECT setval({s}, MAX({c}), true) FROM {} HAVING MAX({c}) >= COALESCE(pg_sequence_last_value({s}::regclass), 0) AND MAX({c}) > 0",
        ident(table, Dialect::Pg)
    )
}

/// 预览脚本:目标库上会执行的结构语句,按执行顺序;复制数据与重置自增以注释标出。
fn preview_sql(src: &Connection, dst: &Connection, d: Dialect, tables: &[TablePlan], fks: &[FkPlan]) -> String {
    let mut out = vec![format!(
        "-- {}",
        comment_text(&t!("core.transfer.preview_header", source = conn_label(src), target = conn_label(dst), count = tables.len()))
    )];
    for tp in exec_order(tables).into_iter().map(|i| &tables[i]) {
        out.push(String::new());
        if let Some(e) = &tp.error {
            out.push(format!("-- {}", comment_text(&t!("core.transfer.preview_table_error", table = &tp.source, error = e))));
            continue;
        }
        let rows = tp.est_rows.map(|n| n.to_string()).unwrap_or_else(|| "?".into());
        out.push(format!(
            "-- {}",
            comment_text(&t!(
                format!("core.transfer.preview_{}", match tp.action { Action::Create => "create", Action::Append => "append", Action::Recreate => "recreate" }),
                source = &tp.source,
                target = &tp.target,
                rows = rows
            ))
        ));
        let cols: Vec<&ColumnPlan> = tp.columns.iter().filter(|c| !c.skipped).collect();
        let insert = |into: &str| {
            format!(
                "-- {}",
                comment_text(&format!(
                    "INSERT INTO {} ({}) VALUES … -- {}",
                    ident(into, d),
                    cols.iter().map(|c| ident(&c.target_name, d)).collect::<Vec<_>>().join(", "),
                    t!("core.transfer.preview_copy")
                ))
            )
        };
        if let Some((tmp, create_tmp)) = &tp.ddl.staging {
            // MySQL 删除重建:先写临时表,写完才删旧表、改名
            out.push(format!("{create_tmp};"));
            out.push(insert(tmp));
            if let Some(drop) = &tp.ddl.drop {
                out.push(format!("{drop};"));
            }
            out.push(format!("RENAME TABLE {} TO {};", ident(tmp, d), ident(&tp.target, d)));
        } else {
            if let Some(drop) = &tp.ddl.drop {
                out.push(format!("{drop};"));
            }
            if let Some(c) = &tp.ddl.create {
                out.push(format!("{c};"));
            }
            out.push(insert(&tp.target));
        }
        for i in &tp.ddl.indexes {
            out.push(format!("{i};"));
        }
        for c in &tp.ddl.serial_cols {
            match d {
                Dialect::Pg if tp.action == Action::Append => out.push(format!(
                    "-- {};",
                    comment_text(&pg_serial_bump(&format!("pg_get_serial_sequence({}, {})", ident(&tp.target, d), ident(c, d)), &tp.target, c))
                )),
                Dialect::Pg => out.push(format!("{};", pg_serial_reset(&tp.target, c))),
                Dialect::Mysql => out.push(format!(
                    "-- {}",
                    comment_text(&format!("ALTER TABLE {} AUTO_INCREMENT = <MAX({}) + 1>;", ident(&tp.target, d), ident(c, d)))
                )),
                Dialect::Sqlite => {}
            }
        }
    }
    if !fks.is_empty() {
        out.push(String::new());
        out.push(format!("-- {}", t!("core.transfer.preview_fks")));
        for f in fks {
            out.push(format!("{};", f.sql));
        }
    }
    out.join("\n") + "\n"
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fk(table_ref: &str) -> Fk {
        Fk {
            name: format!("fk_{table_ref}"),
            columns: vec!["x".into()],
            ref_table: table_ref.into(),
            ref_columns: vec!["id".into()],
            on_delete: "CASCADE".into(),
            on_update: "NO ACTION".into(),
        }
    }

    #[test]
    fn dependency_order_parents_first_cycles_appended() {
        let mut fks = BTreeMap::new();
        fks.insert("order_items".to_string(), vec![fk("orders"), fk("products")]);
        fks.insert("orders".to_string(), vec![fk("customers")]);
        // a ↔ b 成环;self 自引用不算依赖
        fks.insert("a".to_string(), vec![fk("b")]);
        fks.insert("b".to_string(), vec![fk("a")]);
        fks.insert("tree".to_string(), vec![fk("tree")]);
        let tables: Vec<String> =
            ["order_items", "a", "orders", "tree", "b", "products", "customers"].iter().map(|s| s.to_string()).collect();
        let out = order_by_dependencies(&tables, &fks);
        let pos = |n: &str| out.iter().position(|x| x == n).unwrap();
        assert!(pos("customers") < pos("orders"));
        assert!(pos("orders") < pos("order_items"));
        assert!(pos("products") < pos("order_items"));
        assert!(pos("tree") < pos("a"));
        assert_eq!(out.len(), 7);
        assert_eq!(&out[5..], &["a".to_string(), "b".to_string()]);
    }

    #[test]
    fn renamed_objects_follow_table_name() {
        assert_eq!(renamed("users_email_idx", "users", "users", Dialect::Pg), "users_email_idx");
        assert_eq!(renamed("users_email_idx", "users", "people", Dialect::Pg), "people_email_idx");
        assert_eq!(renamed("idx_email", "users", "people", Dialect::Mysql), "people_idx_email");
        assert_eq!(renamed(&"x".repeat(80), "users", "users", Dialect::Mysql).len(), 64);
        assert_eq!(renamed(&"x".repeat(80), "a", "b", Dialect::Pg).len(), 63);
    }

    fn col(name: &str, tt: &str, auto: bool) -> ColumnPlan {
        ColumnPlan {
            name: name.into(),
            target_name: name.into(),
            source_type: tt.into(),
            target_type: tt.into(),
            mapped_type: tt.into(),
            not_null: false,
            auto_inc: auto,
            default: None,
            skipped: false,
            conv: None,
            write_conv: None,
            select: String::new(),
            check: None,
            on_update: None,
        }
    }

    #[test]
    fn create_table_per_dialect() {
        let cols = vec![col("id", "bigint", true), col("name", "text", false)];
        let pk = vec!["id".to_string()];
        let pg = create_sql(Dialect::Pg, Dialect::Mysql, "t", &cols, &pk, &[]);
        assert!(pg.contains("\"id\" bigint GENERATED BY DEFAULT AS IDENTITY NOT NULL"), "{pg}");
        assert!(pg.contains("PRIMARY KEY (\"id\")"));
        let cols_my = vec![col("id", "BIGINT", true), col("name", "LONGTEXT", false)];
        let my = create_sql(Dialect::Mysql, Dialect::Pg, "t", &cols_my, &pk, &[]);
        assert!(my.contains("`id` BIGINT NOT NULL AUTO_INCREMENT"), "{my}");
        assert!(my.ends_with("DEFAULT CHARSET=utf8mb4"));
        let cols_lite = vec![col("id", "INTEGER", true), col("name", "TEXT", false)];
        let lite = create_sql(Dialect::Sqlite, Dialect::Pg, "t", &cols_lite, &pk, &[fk("parent")]);
        assert!(lite.contains("\"id\" INTEGER PRIMARY KEY"), "{lite}");
        assert!(!lite.contains("PRIMARY KEY (\"id\")"));
        assert!(lite.contains("FOREIGN KEY (\"x\") REFERENCES \"parent\" (\"id\") ON DELETE CASCADE"));
    }

    #[test]
    fn serial_reset_sql() {
        assert_eq!(
            pg_serial_reset("Users", "id"),
            "SELECT setval(pg_get_serial_sequence('\"Users\"', 'id'), COALESCE(MAX(\"id\"), 0) + 1, false) FROM \"Users\""
        );
    }
}
