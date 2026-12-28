//! 按连接类型分发的数据库操作(都在 tokio 线程池上执行)。
//!
//! `kind` 是连接类型的 JSON 字符串形式:`"pg"`、`"mysql"`、`"sqlite"`、`"redis"`。

use crate::runtime::{err, from, json, spawn, state};
use datum_core::core::connection::DbKind;
use datum_core::pg::edit::{CellEdit, RowDelete};
use datum_core::{exec, service};
use nsh_core::JsonValue;
use nsh_core::prelude::*;

fn kind_of(kind: &str) -> Result<DbKind, String> {
    from(JsonValue::String(kind.to_string()), "kind")
}

/// 数据库操作:连接、取对象、执行 SQL、表结构、提交编辑、Redis。
#[module]
pub struct Db;

#[module]
impl Db {
    /// 建立连接(读取已保存配置与密码)。
    pub async fn connect(kind: String, id: String) -> Result<(), String> {
        let k = kind_of(&kind)?;
        spawn(async move { service::connect(&state(), &k, &id).await })
            .await?
            .map_err(err)
    }

    /// 唤醒探测:`"ok"`,或会话正忙跳过时 `"busy"`;断了以「连接已断开」报错。
    pub async fn ping(kind: String, id: String) -> Result<JsonValue, String> {
        let k = kind_of(&kind)?;
        spawn(async move { service::ping(&state(), &k, &id).await })
            .await?
            .map_err(err)
            .and_then(json)
    }

    /// 断开连接。
    pub async fn disconnect(kind: String, id: String) -> Result<(), String> {
        let k = kind_of(&kind)?;
        spawn(async move { service::disconnect(&state(), &k, &id).await }).await
    }

    /// 对象列表:关系库为表名,Redis 为 key。
    pub async fn list_objects(kind: String, id: String) -> Result<JsonValue, String> {
        let k = kind_of(&kind)?;
        spawn(async move { service::list_objects(&state(), &k, &id).await })
            .await?
            .map_err(err)
            .and_then(json)
    }

    /// 实例下的库列表。
    pub async fn list_databases(kind: String, id: String) -> Result<JsonValue, String> {
        let k = kind_of(&kind)?;
        spawn(async move { service::list_databases(&state(), &k, &id).await })
            .await?
            .map_err(err)
            .and_then(json)
    }

    /// 补全用的整库结构,一次取齐:`{ columns: { 表名: [{ name, dataType }] }, foreignKeys }`。
    pub async fn completion_schema(kind: String, id: String) -> Result<JsonValue, String> {
        let k = kind_of(&kind)?;
        spawn(async move { service::completion_schema(&state(), &k, &id).await })
            .await?
            .map_err(err)
            .and_then(json)
    }

    /// 整库的列信息:`{ 表名: [{ name, dataType }] }`(补全与 AI 上下文)。
    pub async fn fetch_columns(kind: String, id: String) -> Result<JsonValue, String> {
        let k = kind_of(&kind)?;
        spawn(async move { service::fetch_columns(&state(), &k, &id).await })
            .await?
            .map_err(err)
            .and_then(json)
    }

    /// 执行 SQL:`{ columns, rows, affected }`。`max_rows` 为 null 时不限行数;
    /// `run` 是这次执行的 id,给了才能用 `cancel_query` 停止。
    pub async fn query(
        kind: String,
        id: String,
        sql: String,
        max_rows: Option<u32>,
        run: Option<String>,
    ) -> Result<JsonValue, String> {
        let k = kind_of(&kind)?;
        spawn(async move { let st = state(); exec::scope(&st.runs, run.as_deref(), service::query(&st, &k, &id, &sql, max_rows)).await })
            .await?
            .map_err(err)
            .and_then(json)
    }

    /// 在只读会话里执行 SQL(免确认执行的最后一道保险)。
    pub async fn query_read_only(
        kind: String,
        id: String,
        sql: String,
        max_rows: Option<u32>,
        run: Option<String>,
    ) -> Result<JsonValue, String> {
        let k = kind_of(&kind)?;
        spawn(async move { let st = state(); exec::scope(&st.runs, run.as_deref(), service::query_read_only(&st, &k, &id, &sql, max_rows)).await })
            .await?
            .map_err(err)
            .and_then(json)
    }

    /// 停止 `run` 这次执行(Redis 不支持,返回 false):正在跑就在数据库端中止,还在排队就不再执行,
    /// 同一连接上别的执行不受影响。返回是否发出了有效的取消;被停的那次以「已取消」报错结束。
    pub async fn cancel_query(kind: String, id: String, run: String) -> Result<bool, String> {
        let k = kind_of(&kind)?;
        spawn(async move { service::stop_run(&state(), &k, &id, &run).await })
            .await?
            .map_err(err)
    }

    /// 预估一条写语句的影响范围(只读执行改写后的 COUNT 与预览):
    /// `{ count, wholeTable, columns, rows }`;改写不了的语句返回 null。
    pub async fn write_impact(kind: String, id: String, sql: String) -> Result<JsonValue, String> {
        let k = kind_of(&kind)?;
        spawn(async move { service::write_impact(&state(), &k, &id, &sql).await })
            .await?
            .map_err(err)
            .and_then(json)
    }

    /// MySQL / MariaDB 改表结构语句的风险评估(只读版本与表信息,不执行 ALTER):
    /// `{ ops, algorithm, rebuild, blocksWrites, risk, rows, bytes, duration, guarded, … }`;
    /// 不是 MySQL 或不是改表结构的语句返回 null。
    pub async fn alter_assess(kind: String, id: String, sql: String, run: Option<String>) -> Result<JsonValue, String> {
        let k = kind_of(&kind)?;
        spawn(async move { let st = state(); exec::scope(&st.runs, run.as_deref(), service::alter_assess(&st, &k, &id, &sql)).await })
            .await?
            .map_err(err)
            .and_then(json)
    }

    /// 执行写语句前的撤销准备:抓取会被改动的原始行,生成反向语句
    /// `{ statements, rows, reason }`(不能撤销时 statements 为空、reason 说明原因)。
    pub async fn undo_prepare(kind: String, id: String, sql: String, run: Option<String>) -> Result<JsonValue, String> {
        let k = kind_of(&kind)?;
        spawn(async move { let st = state(); exec::scope(&st.runs, run.as_deref(), service::undo_prepare(&st, &k, &id, &sql)).await })
            .await?
            .map_err(err)
            .and_then(json)
    }

    /// 表格提交前的撤销准备:暂存的改动写成等价 SQL 抓快照。
    /// `{ statements: 等价 SQL, undo: { statements, rows, reason, snapshots } }`。
    pub async fn grid_undo_prepare(kind: String, id: String, edits: JsonValue, deletes: JsonValue) -> Result<JsonValue, String> {
        let k = kind_of(&kind)?;
        let edits: Vec<CellEdit> = from(edits, "edits")?;
        let deletes: Vec<RowDelete> = from(deletes, "deletes")?;
        let (sql, undo) = spawn(async move { service::grid_undo_prepare(&state(), &k, &id, &edits, &deletes).await })
            .await?
            .map_err(err)?;
        json(serde_json::json!({ "statements": sql, "undo": undo }))
    }

    /// 表结构:列、主键、索引等。
    pub async fn table_detail(kind: String, id: String, table: String) -> Result<JsonValue, String> {
        let k = kind_of(&kind)?;
        spawn(async move { service::table_detail(&state(), &k, &id, &table).await })
            .await?
            .map_err(err)
            .and_then(json)
    }

    /// 单事务提交暂存的编辑与删除,返回受影响行数。
    pub async fn commit_edits(
        kind: String,
        id: String,
        edits: JsonValue,
        deletes: JsonValue,
    ) -> Result<f64, String> {
        let k = kind_of(&kind)?;
        let edits: Vec<CellEdit> = from(edits, "edits")?;
        let deletes: Vec<RowDelete> = from(deletes, "deletes")?;
        spawn(async move { service::commit_edits(&state(), &k, &id, edits, deletes).await })
            .await?
            .map(|n| n as f64)
            .map_err(err)
    }

    /// 逐条执行导入的语句,返回成功条数。
    pub async fn import_sql(kind: String, id: String, statements: Vec<String>) -> Result<f64, String> {
        let k = kind_of(&kind)?;
        spawn(async move { service::import_sql(&state(), &k, &id, statements).await })
            .await?
            .map(|n| n as f64)
            .map_err(err)
    }

    /// 导入 SQL:后台开始(单事务),用 `import_sql_progress` 轮询、`import_sql_cancel` 取消。
    pub async fn import_sql_start(kind: String, id: String, statements: Vec<String>) -> Result<(), String> {
        let k = kind_of(&kind)?;
        spawn(async move { service::import_sql_start(state(), k, &id, statements) })
            .await?
            .map_err(err)
    }

    /// 导入 SQL 的进度 `{ doneStatements, total, done, cancelled, error, count }`;没开始过为 null。
    pub fn import_sql_progress(id: String) -> Result<JsonValue, String> {
        json(service::import_sql_progress(&state(), &id))
    }

    /// 取消进行中的导入 SQL(下一条语句前生效,整个事务回滚)。
    pub fn import_sql_cancel(id: String) -> Result<(), String> {
        service::import_sql_cancel(&state(), &id);
        Ok(())
    }

    /// SQLite:连接上 legacy_alter_table / foreign_keys 的当前值 `{ legacyAlterTable, foreignKeys }`。
    pub async fn sqlite_session_flags(id: String, run: Option<String>) -> Result<JsonValue, String> {
        spawn(async move { let st = state(); exec::scope(&st.runs, run.as_deref(), service::sqlite_session_flags(&st, &id)).await })
            .await?
            .map_err(err)
            .and_then(json)
    }

    /// SQLite:多语句执行出错后善后——回滚未结束的事务、恢复执行前的设置;返回是否回滚了事务。
    pub async fn sqlite_recover(id: String, before: JsonValue, run: Option<String>) -> Result<bool, String> {
        let before = from(before, "before")?;
        spawn(async move { let st = state(); exec::scope(&st.runs, run.as_deref(), service::sqlite_recover(&st, &id, &before)).await })
            .await?
            .map_err(err)
    }

    /// SQLite 改表结构:表的现状 `{ table, createSql, columns, fks, objects, names, referencedBy, foreignKeysOn, legacyAlterTable }`。
    pub async fn sqlite_alter_load(id: String, table: String) -> Result<JsonValue, String> {
        spawn(async move { service::sqlite_alter_load(&state(), &id, &table).await })
            .await?
            .map_err(err)
            .and_then(json)
    }

    /// SQLite 改表结构:生成脚本 `{ mode, sql, statements, fkCheck, foreignKeysOff, warnings }`(不执行)。
    pub async fn sqlite_alter_preview(id: String, plan: JsonValue) -> Result<JsonValue, String> {
        let plan = from(plan, "plan")?;
        spawn(async move { service::sqlite_alter_preview(&state(), &id, &plan).await })
            .await?
            .map_err(err)
            .and_then(json)
    }

    /// SQLite 改表结构:核对脚本与预览一致后在一个事务里执行 `{ applied, violations }`;
    /// 外键检查不过时整体回滚,applied 为 false。
    pub async fn sqlite_alter_apply(id: String, plan: JsonValue, expected_sql: String) -> Result<JsonValue, String> {
        let plan = from(plan, "plan")?;
        spawn(async move { service::sqlite_alter_apply(&state(), &id, &plan, &expected_sql).await })
            .await?
            .map_err(err)
            .and_then(json)
    }

    /// SQLite 导入 CSV / JSON:预览文件开头 `{ format, delimiter, jsonLines, columns, rows, tableName, badEncoding, … }`。
    pub async fn sqlite_import_preview(source: JsonValue) -> Result<JsonValue, String> {
        let src = from(source, "source")?;
        spawn(async move { service::sqlite_import_preview(&src) })
            .await?
            .map_err(err)
            .and_then(json)
    }

    /// SQLite 导入 CSV / JSON:后台开始(建表或追加,单事务),用 `sqlite_import_progress` 轮询。
    pub async fn sqlite_import_start(id: String, plan: JsonValue) -> Result<(), String> {
        let plan = from(plan, "plan")?;
        spawn(async move { service::sqlite_import_start(&state(), &id, plan) })
            .await?
            .map_err(err)
    }

    /// SQLite 导入的进度 `{ rows, bytes, totalBytes, done, cancelled, error, skipped }`;没开始过为 null。
    pub fn sqlite_import_progress(id: String) -> Result<JsonValue, String> {
        json(service::sqlite_import_progress(&state(), &id))
    }

    /// 取消进行中的 SQLite 导入(整体回滚)。
    pub fn sqlite_import_cancel(id: String) -> Result<(), String> {
        service::sqlite_import_cancel(&state(), &id);
        Ok(())
    }

    /// 建表语句(DDL)。
    pub async fn create_table_ddl(kind: String, id: String, table: String) -> Result<String, String> {
        let k = kind_of(&kind)?;
        spawn(async move { service::create_table_ddl(&state(), &k, &id, &table).await })
            .await?
            .map_err(err)
    }

    /// Redis:读取一个 key 的值与详情 `[value, detail]`。
    pub async fn redis_get_key(id: String, key: String) -> Result<JsonValue, String> {
        spawn(async move { service::redis_get_key(&state(), &id, &key).await })
            .await?
            .map_err(err)
            .and_then(json)
    }

    /// Redis:执行一条命令,返回文本结果。
    pub async fn redis_exec(id: String, command: String) -> Result<String, String> {
        spawn(async move { service::redis_exec(&state(), &id, &command).await })
            .await?
            .map_err(err)
    }

    /// Redis 分析排行榜里的 key:查看值(集群模式下 `node` 是它所在的主节点;集合类最多取 1000 个元素)。
    pub async fn redis_key_on(id: String, node: Option<String>, key: String) -> Result<JsonValue, String> {
        spawn(async move { service::redis_key_on(&state(), &id, node.as_deref(), &key).await })
            .await?
            .map_err(err)
            .and_then(json)
    }

    /// Redis 分析排行榜里的 key:删除(UNLINK,老版本 DEL)。返回删掉的个数。
    pub async fn redis_delete_key(id: String, node: Option<String>, key: String) -> Result<i64, String> {
        spawn(async move { service::redis_delete_key(&state(), &id, node.as_deref(), &key).await })
            .await?
            .map_err(err)
    }

    /// Redis:key 详情 `{ key, keyType, ttl, size }`(集群模式下在 `node` 上读)。
    pub async fn redis_key_detail_on(id: String, node: Option<String>, key: String) -> Result<JsonValue, String> {
        spawn(async move { service::redis_key_detail_on(&state(), &id, node.as_deref(), &key).await })
            .await?
            .map_err(err)
            .and_then(json)
    }

    /// Redis:元素级编辑,`edit` 形如 `{ op: "hashSet", field, value, oldField }`(见 core 的 `KeyEdit`)。
    /// 返回 `{ changed, id }`。集群模式下在 key 所在的 `node` 上执行。
    pub async fn redis_edit(id: String, node: Option<String>, key: String, edit: JsonValue) -> Result<JsonValue, String> {
        let e: datum_core::rds::edit::KeyEdit = from(edit, "edit")?;
        spawn(async move { service::redis_edit(&state(), &id, node.as_deref(), &key, &e).await })
            .await?
            .map_err(err)
            .and_then(json)
    }

    /// Redis:设置 TTL(秒,EXPIRE);`seconds` 为 null 时移除(PERSIST)。
    pub async fn redis_set_ttl(id: String, node: Option<String>, key: String, seconds: Option<f64>) -> Result<(), String> {
        let secs = seconds.map(|s| s as i64);
        spawn(async move { service::redis_set_ttl(&state(), &id, node.as_deref(), &key, secs).await })
            .await?
            .map_err(err)
    }

    /// Redis:重命名 key(RENAMENX,目标已存在时报错)。
    pub async fn redis_rename(id: String, node: Option<String>, key: String, new_key: String) -> Result<(), String> {
        spawn(async move { service::redis_rename(&state(), &id, node.as_deref(), &key, &new_key).await })
            .await?
            .map_err(err)
    }

    /// Redis:新建 key,`spec` 为 `{ key, keyType, items, ttl }`(见 core 的 `NewKey`)。
    pub async fn redis_create_key(id: String, node: Option<String>, spec: JsonValue) -> Result<(), String> {
        let s: datum_core::rds::edit::NewKey = from(spec, "spec")?;
        spawn(async move { service::redis_create_key(&state(), &id, node.as_deref(), &s).await })
            .await?
            .map_err(err)
    }

    /// Redis Stream:按 ID 范围取一页 `{ entries: [{ id, fields }], next, length }`;`rev` 为倒序(XREVRANGE)。
    pub async fn redis_stream_range(
        id: String,
        node: Option<String>,
        key: String,
        start: String,
        end: String,
        count: u32,
        rev: bool,
    ) -> Result<JsonValue, String> {
        let q = datum_core::rds::edit::StreamRange { start, end, count: count as usize, rev };
        spawn(async move { service::redis_stream_range(&state(), &id, node.as_deref(), &key, &q).await })
        .await?
        .map_err(err)
        .and_then(json)
    }

    /// Redis Stream:消费组(XINFO GROUPS)、各组消费者(XINFO CONSUMERS)与待确认摘要(XPENDING)。
    pub async fn redis_stream_groups(id: String, node: Option<String>, key: String) -> Result<JsonValue, String> {
        spawn(async move { service::redis_stream_groups(&state(), &id, node.as_deref(), &key).await })
            .await?
            .map_err(err)
            .and_then(json)
    }

    /// Redis:按查看格式识别 / 解码一个值(只读查看用)。`b64` 为非 UTF-8 单元格的原始字节(KeyValue 的 `raw`),
    /// 没有时用 `text` 本身的字节。`format`:auto / text / hex / json / msgpack / gzip / zlib / java / protobuf。
    /// 解不出来回退到文本 / 十六进制,不报错;返回 `{ format, layers, text, tree, fallback, notes, size }`。
    pub async fn redis_decode(text: String, b64: Option<String>, format: String) -> Result<JsonValue, String> {
        let f: datum_core::rds::decode::Format = from(JsonValue::String(format), "format")?;
        // 解压最多 10 MB、解析大值也要一会儿:放到线程池上,不卡界面
        spawn(async move { datum_core::rds::decode::decode_cell(&text, b64.as_deref(), f) })
            .await?
            .and_then(json)
    }

    /// Redis 分析:概览(INFO 里的内存、命中率、key 数等)。
    pub async fn redis_overview(id: String) -> Result<JsonValue, String> {
        spawn(async move { service::redis_overview(&state(), &id).await })
            .await?
            .map_err(err)
            .and_then(json)
    }

    /// Redis 分析:最近 50 条慢日志。
    pub async fn redis_slowlog(id: String) -> Result<JsonValue, String> {
        spawn(async move { service::redis_slowlog(&state(), &id).await })
            .await?
            .map_err(err)
            .and_then(json)
    }

    /// Redis 分析:开始整库扫描(后台进行,用 `redis_analysis_report` 轮询)。
    pub async fn redis_analysis_start(id: String) -> Result<(), String> {
        spawn(async move { service::redis_analysis_start(&state(), &id).await })
            .await?
            .map_err(err)
    }

    /// Redis 分析:当前汇总;没开始过为 null。
    pub async fn redis_analysis_report(id: String) -> Result<JsonValue, String> {
        spawn(async move { service::redis_analysis_report(&state(), &id).await })
            .await
            .and_then(json)
    }

    /// Redis 分析:取消进行中的扫描。
    pub async fn redis_analysis_cancel(id: String) -> Result<(), String> {
        spawn(async move { service::redis_analysis_cancel(&state(), &id).await }).await
    }
    /// Redis 实时:开始 Pub/Sub 会话(专用连接),`subs` 为 `[{ pattern, name }]`(可以为空,之后再加)。
    /// 返回会话 id,之后用 `redis_live_poll` 轮询消息;关 tab 时务必 `redis_live_close`。
    pub async fn redis_pubsub_start(id: String, subs: JsonValue) -> Result<String, String> {
        let s: Vec<datum_core::rds::live::Sub> = from(subs, "subs")?;
        spawn(async move { service::redis_pubsub_start(&state(), &id, s).await })
            .await?
            .map_err(err)
    }

    /// Redis 实时:开始 MONITOR(专用连接),`seconds` 秒后自动停止(最长 600);`filter` 为 `{ command, key }`。
    pub async fn redis_monitor_start(id: String, seconds: f64, filter: JsonValue) -> Result<String, String> {
        let f: datum_core::rds::live::MonitorFilter = from(filter, "filter")?;
        let secs = if seconds.is_finite() && seconds > 0.0 { seconds as u64 } else { datum_core::rds::live::MONITOR_DEFAULT_SECS };
        spawn(async move { service::redis_monitor_start(&state(), &id, secs, f).await })
            .await?
            .map_err(err)
    }

    /// Redis 实时:序号大于 `since` 的消息(最多 `limit` 条)与会话状态。
    pub async fn redis_live_poll(session: String, since: f64, limit: f64) -> Result<JsonValue, String> {
        spawn(async move { service::redis_live_poll(&state(), &session, since.max(0.0) as u64, limit.max(1.0) as usize).await })
            .await?
            .map_err(err)
            .and_then(json)
    }

    /// Redis 实时:一条消息保存下来的完整内容(最多 1 MB);已被丢掉时为 null。
    pub async fn redis_live_detail(session: String, seq: f64) -> Result<JsonValue, String> {
        spawn(async move { service::redis_live_detail(&state(), &session, seq.max(0.0) as u64).await })
            .await?
            .map_err(err)
            .and_then(json)
    }

    /// Redis 实时:在进行中的 Pub/Sub 会话上增加订阅。
    pub async fn redis_live_subscribe(session: String, subs: JsonValue) -> Result<(), String> {
        let s: Vec<datum_core::rds::live::Sub> = from(subs, "subs")?;
        spawn(async move { service::redis_live_subscribe(&state(), &session, &s).await })
            .await?
            .map_err(err)
    }

    /// Redis 实时:取消订阅。
    pub async fn redis_live_unsubscribe(session: String, subs: JsonValue) -> Result<(), String> {
        let s: Vec<datum_core::rds::live::Sub> = from(subs, "subs")?;
        spawn(async move { service::redis_live_unsubscribe(&state(), &session, &s).await })
            .await?
            .map_err(err)
    }

    /// Redis 实时:换 MONITOR 的过滤条件 `{ command, key }`(本地过滤,缓冲里不符合的一并拿掉)。
    pub async fn redis_live_filter(session: String, filter: JsonValue) -> Result<(), String> {
        let f: datum_core::rds::live::MonitorFilter = from(filter, "filter")?;
        spawn(async move { service::redis_live_filter(&state(), &session, f).await })
            .await?
            .map_err(err)
    }

    /// Redis 实时:清空缓冲。
    pub async fn redis_live_clear(session: String) -> Result<(), String> {
        spawn(async move { service::redis_live_clear(&state(), &session).await })
            .await?
            .map_err(err)
    }

    /// Redis 实时:停止接收(退订、关专用连接、结束后台任务);缓冲留着,还能看详情。
    pub async fn redis_live_stop(session: String) -> Result<(), String> {
        spawn(async move { service::redis_live_stop(&state(), &session).await }).await
    }

    /// Redis 实时:停止并移除会话,释放缓冲(关 tab、开始新会话时)。
    pub async fn redis_live_close(session: String) -> Result<(), String> {
        spawn(async move { service::redis_live_close(&state(), &session).await }).await
    }

    /// Redis:执行 Lua 脚本 `req = { script, keys, args }`(EVAL,专用连接,等到脚本结束)。
    /// `run` 是界面生成的执行 id,用于 `redis_eval_abandon`。返回 `{ value, hint, elapsedMs, truncated, db }`;
    /// 服务器回的错误也在 `value` 里(`type: "error"`),连不上等才是失败。
    pub async fn redis_eval(id: String, run: String, req: JsonValue) -> Result<JsonValue, String> {
        let r: datum_core::rds::lua::EvalRequest = from(req, "req")?;
        spawn(async move { service::redis_eval(&state(), &id, &run, r).await })
            .await?
            .map_err(err)
            .and_then(json)
    }

    /// Redis:放弃等待一次脚本执行(关掉它的专用连接;服务器上的脚本不会因此停下)。
    pub async fn redis_eval_abandon(run: String) -> Result<(), String> {
        spawn(async move { service::redis_eval_abandon(&state(), &run).await }).await
    }

    /// Redis:SCRIPT KILL(另开一条专用连接),返回 `{ status: "killed" | "notBusy" | "unkillable" | "failed", message }`。
    pub async fn redis_script_kill(id: String) -> Result<JsonValue, String> {
        spawn(async move { service::redis_script_kill(&state(), &id).await })
            .await?
            .map_err(err)
            .and_then(json)
    }

    /// Redis:是否集群模式。
    pub async fn redis_cluster_enabled(id: String) -> Result<bool, String> {
        spawn(async move { service::redis_cluster_enabled(&state(), &id).await })
            .await?
            .map_err(err)
    }

    /// Redis:PUBLISH,返回收到消息的订阅者数。
    pub async fn redis_publish(id: String, channel: String, message: String) -> Result<i64, String> {
        spawn(async move { service::redis_publish(&state(), &id, &channel, &message).await })
            .await?
            .map_err(err)
    }

    /// 诊断:某个库支持的分区(PG / MySQL / SQLite;其他类型为空数组)。
    pub fn diag_sections(kind: String) -> Result<JsonValue, String> {
        json(service::diag_sections(&kind_of(&kind)?))
    }

    /// 诊断:查询一个分区 `{ columns, rows, unavailable }`。
    pub async fn diag_run(kind: String, id: String, section: String) -> Result<JsonValue, String> {
        let k = kind_of(&kind)?;
        spawn(async move { service::diag_run(&state(), &k, &id, &section).await })
            .await?
            .map_err(err)
            .and_then(json)
    }

    /// 诊断:取消 / 终止会话、VACUUM 等;`args` 取自分区声明的目标列。
    pub async fn diag_act(kind: String, id: String, action: String, args: Vec<String>) -> Result<(), String> {
        let k = kind_of(&kind)?;
        let a: datum_core::diag::Action = from(JsonValue::String(action), "action")?;
        spawn(async move { service::diag_act(&state(), &k, &id, a, &args).await })
            .await?
            .map_err(err)
    }

    /// 补全用的外键:物理外键 + 按命名推断的(`[{ constraint, table, column, refTable, refColumn, inferred }]`)。
    pub async fn foreign_keys(kind: String, id: String) -> Result<JsonValue, String> {
        let k = kind_of(&kind)?;
        spawn(async move { service::foreign_keys(&state(), &k, &id).await })
            .await?
            .map_err(err)
            .and_then(json)
    }

    /// 补全用:低基数列的实际取值(最多 30 个);不是枚举类的列为 null。
    pub async fn distinct_values(
        kind: String,
        id: String,
        table: String,
        column: String,
        data_type: String,
    ) -> Result<JsonValue, String> {
        let k = kind_of(&kind)?;
        spawn(async move { service::distinct_values(&state(), &k, &id, &table, &column, &data_type).await })
            .await?
            .map_err(err)
            .and_then(json)
    }

    /// 补全 JSON 键名用的键树(取前若干行推断,只读 + 限时):`{ keys: [{ name, count, tree }], items? }`;
    /// 只做 PG,其他库为 null。
    pub async fn json_key_tree(kind: String, id: String, table: String, column: String) -> Result<JsonValue, String> {
        let k = kind_of(&kind)?;
        spawn(async move { service::json_key_tree(&state(), &k, &id, &table, &column).await })
            .await?
            .map_err(err)
            .and_then(json)
    }

    /// 执行计划:`{ tree, raw, analyzed, totalMs }`;`analyze` 会真正执行(只接受只读语句,只读会话里限时)。
    pub async fn explain_plan(kind: String, id: String, sql: String, analyze: bool, run: Option<String>) -> Result<JsonValue, String> {
        let k = kind_of(&kind)?;
        spawn(async move { let st = state(); exec::scope(&st.runs, run.as_deref(), datum_core::explain::explain(&st, &k, &id, &sql, analyze)).await })
            .await?
            .map_err(err)
            .and_then(json)
    }

    /// 索引建议:规则候选(`with_ai` 时再请 AI 补充)并验证,不在库里建任何东西:
    /// `{ sql, mode, note, installSql, baseline, candidates: [{ …, verify }], combo, ai }`。
    pub async fn index_advise(kind: String, id: String, sql: String, with_ai: bool) -> Result<JsonValue, String> {
        let k = kind_of(&kind)?;
        let opts = datum_core::advisor::Options { with_ai, ..Default::default() };
        spawn(async move { datum_core::advisor::advise(&state(), &k, &id, &sql, &opts).await })
            .await?
            .map_err(err)
            .and_then(json)
    }

    /// 表结构对比:`{ tables: [{ name, status, changes }], same, sql }`;脚本让目标库与源库一致。
    pub async fn schema_diff(kind: String, source_id: String, target_id: String) -> Result<JsonValue, String> {
        let k = kind_of(&kind)?;
        spawn(async move { datum_core::schema_diff::compare(&state(), &k, &source_id, &target_id).await })
            .await?
            .map_err(err)
            .and_then(json)
    }

    /// 数据对比:两张表的结构对照 `{ primaryKey, targetPrimaryKey, uniqueKeys, common, onlySource, onlyTarget }`。
    pub async fn data_diff_inspect(kind: String, source: JsonValue, target: JsonValue) -> Result<JsonValue, String> {
        let k = kind_of(&kind)?;
        let source: datum_core::data_diff::Side = from(source, "source")?;
        let target: datum_core::data_diff::Side = from(target, "target")?;
        spawn(async move { datum_core::data_diff::inspect(&state(), &k, &source, &target).await })
            .await?
            .map_err(err)
            .and_then(json)
    }

    /// 数据对比:后台开始,返回任务 id;用 `data_diff_progress` 轮询。
    pub async fn data_diff_start(spec: JsonValue) -> Result<String, String> {
        let spec: datum_core::data_diff::Spec = from(spec, "spec")?;
        spawn(async move {
            let st = state();
            st.data_diffs.start(st.clone(), spec)
        })
        .await
    }

    /// 数据对比的进度 `{ sourceRows, targetRows, done, cancelled, error, report }`;任务不存在为 null。
    pub fn data_diff_progress(job: String) -> Result<JsonValue, String> {
        json(state().data_diffs.progress(&job))
    }

    /// 取消进行中的数据对比(在两块之间生效)。
    pub fn data_diff_cancel(job: String) -> Result<(), String> {
        state().data_diffs.cancel(&job);
        Ok(())
    }

    /// 丢弃数据对比任务(释放差异行)。
    pub fn data_diff_close(job: String) -> Result<(), String> {
        state().data_diffs.close(&job);
        Ok(())
    }

    /// 跨库迁移:规划(只读两边的结构)
    /// `{ sourceKind, targetKind, targetEnv, tables, foreignKeys, sql, destructive, needsConfirm, blocked }`。
    pub async fn transfer_plan(opts: JsonValue) -> Result<JsonValue, String> {
        let opts: datum_core::transfer::Options = from(opts, "opts")?;
        spawn(async move { service::transfer_plan(&state(), &opts).await })
            .await?
            .map_err(err)
            .and_then(json)
    }

    /// 跨库迁移:后台开始,返回任务 id;用 `transfer_progress` 轮询。
    pub async fn transfer_start(opts: JsonValue) -> Result<String, String> {
        let opts: datum_core::transfer::Options = from(opts, "opts")?;
        spawn(async move { service::transfer_start(&state(), opts).await })
            .await?
            .map_err(err)
    }

    /// 迁移进度 `{ tables, current, done, cancelled, error, fkErrors, ms }`;任务不存在为 null。
    pub fn transfer_progress(job: String) -> Result<JsonValue, String> {
        json(service::transfer_progress(&state(), &job))
    }

    /// 取消迁移:当前表回滚,已完成的表保留。
    pub fn transfer_cancel(job: String) -> Result<(), String> {
        service::transfer_cancel(&state(), &job);
        Ok(())
    }

    /// 数据对比的同步脚本(让目标表与源表一致);`include_deletes` 为 false 时 DELETE 被注释。
    pub fn data_diff_script(job: String, include_deletes: bool) -> Result<String, String> {
        state().data_diffs.script(&job, include_deletes).map_err(err)
    }
}
