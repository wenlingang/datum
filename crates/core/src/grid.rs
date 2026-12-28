//! 结果网格的客户端逻辑:筛选、排序、导出、单元格分级与列宽适配。

use crate::json::{self, Kind, Node, PathSeg};
use rust_i18n::t;
use std::cmp::Ordering;
use std::sync::atomic::{AtomicBool, Ordering as AtomicOrdering};

pub type Cell = Option<String>;

// ---------------------------------------------------------------- 排序

/// 单元格按数字解析;空白、文本与 NaN 为 None(NaN 和谁都比不出大小,只能当文本)。
fn cell_number(v: &str) -> Option<f64> {
    v.trim().parse::<f64>().ok().filter(|n| !n.is_nan())
}

/// 数字文本的精确形式:(数量级, 去掉首尾零的有效数字)。零为 None 数量级;`inf` 比任何有限值都大。
fn exact_magnitude(v: &str) -> (Option<i64>, String) {
    let t = v.trim().trim_start_matches(['+', '-']);
    if !t.starts_with(|c: char| c.is_ascii_digit() || c == '.') {
        return (Some(i64::MAX), String::new());
    }
    let (mantissa, exp) = t.split_once(['e', 'E']).unwrap_or((t, "0"));
    let exp = exp.parse::<i64>().unwrap_or(if exp.starts_with('-') { i64::MIN / 2 } else { i64::MAX / 2 });
    let (int, frac) = mantissa.split_once('.').unwrap_or((mantissa, ""));
    let digits = format!("{int}{frac}");
    let significant = digits.trim_start_matches('0');
    if significant.is_empty() {
        return (None, String::new());
    }
    let leading_zeros = digits.len() - significant.len();
    let magnitude = (int.len() as i64 - leading_zeros as i64).saturating_add(exp);
    (Some(magnitude), significant.trim_end_matches('0').to_string())
}

/// 数字比较:先比 f64;相等时再按原文精确比(超过 2^53 的相邻整数转成 f64 后分不出大小)。
fn compare_numbers(a: &str, na: f64, b: &str, nb: f64) -> Ordering {
    na.partial_cmp(&nb).unwrap_or(Ordering::Equal).then_with(|| {
        if a == b {
            return Ordering::Equal;
        }
        let (ea, eb) = (exact_magnitude(a), exact_magnitude(b));
        if ea.0.is_none() && eb.0.is_none() {
            return Ordering::Equal;
        }
        // 溢出成 ±inf、下溢成 ±0 时 f64 看不出符号的差别,以原文为准
        let negative = |v: &str, e: &(Option<i64>, String)| e.0.is_some() && v.trim().starts_with('-');
        match (negative(a, &ea), negative(b, &eb)) {
            (true, false) => Ordering::Less,
            (false, true) => Ordering::Greater,
            (true, true) => eb.cmp(&ea),
            (false, false) => ea.cmp(&eb),
        }
    })
}

/// 单元格比较(筛选用):两边都能解析为数字时按数值,其余按字符串。NULL 由调用方单独处理。
/// 数字与文本混排时它不是全序(`10` < `9a`、`9` < `10`、`9a` > `9`……会成环),排序用 [`sort_order`]。
pub fn compare_cells(a: &str, b: &str) -> Ordering {
    match (cell_number(a), cell_number(b)) {
        (Some(na), Some(nb)) => compare_numbers(a, na, b, nb),
        _ => a.cmp(b),
    }
}

/// 排序用的比较:数字按数值、统一排在文本前,是全序。`na` / `nb` 为预先解析好的数值。
fn compare_for_sort(a: &str, na: Option<f64>, b: &str, nb: Option<f64>) -> Ordering {
    match (na, nb) {
        (Some(na), Some(nb)) => compare_numbers(a, na, b, nb),
        (Some(_), None) => Ordering::Less,
        (None, Some(_)) => Ordering::Greater,
        (None, None) => a.cmp(b),
    }
}

/// 给一组值排序:数字按数值、排在文本前。
pub fn sort_values(values: &mut [String]) {
    values.sort_by(|a, b| compare_for_sort(a, cell_number(a), b, cell_number(b)));
}

/// 按某列排序后的行下标(稳定排序)。数字按数值、统一排在文本前;NULL 始终排在最后,与方向无关。
pub fn sort_order(rows: &[Vec<Cell>], col_ix: usize, descending: bool) -> Vec<usize> {
    // 每行的数值先解析一次:以前每次比较都解析两边,10 万行要解析几百万次
    let nums: Vec<Option<f64>> = rows.iter().map(|r| r[col_ix].as_deref().and_then(cell_number)).collect();
    let mut order: Vec<usize> = (0..rows.len()).collect();
    order.sort_by(|&ia, &ib| match (&rows[ia][col_ix], &rows[ib][col_ix]) {
        (None, None) => Ordering::Equal,
        (None, _) => Ordering::Greater,
        (_, None) => Ordering::Less,
        (Some(a), Some(b)) => {
            let o = compare_for_sort(a, nums[ia], b, nums[ib]);
            if descending {
                o.reverse()
            } else {
                o
            }
        }
    });
    order
}

/// 按某列对行排序(返回新数组)。NULL 始终排在最后,与方向无关。
pub fn sort_rows(rows: &[Vec<Cell>], col_ix: usize, descending: bool) -> Vec<Vec<Cell>> {
    sort_order(rows, col_ix, descending)
        .into_iter()
        .map(|i| rows[i].clone())
        .collect()
}

// ---------------------------------------------------------------- 筛选

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FilterOp {
    Contains,
    Eq,
    Ne,
    Starts,
    Ends,
    Gt,
    Lt,
    Gte,
    Lte,
    Empty,
    NotEmpty,
}

impl FilterOp {
    pub const ALL: [FilterOp; 11] = [
        Self::Contains,
        Self::Eq,
        Self::Ne,
        Self::Starts,
        Self::Ends,
        Self::Gt,
        Self::Lt,
        Self::Gte,
        Self::Lte,
        Self::Empty,
        Self::NotEmpty,
    ];

    pub fn label(self) -> String {
        match self {
            Self::Contains => t!("core.filter.contains"),
            Self::Eq => t!("core.filter.eq"),
            Self::Ne => t!("core.filter.ne"),
            Self::Starts => t!("core.filter.starts"),
            Self::Ends => t!("core.filter.ends"),
            Self::Gt => t!("core.filter.gt"),
            Self::Lt => t!("core.filter.lt"),
            Self::Gte => t!("core.filter.gte"),
            Self::Lte => t!("core.filter.lte"),
            Self::Empty => t!("core.filter.empty"),
            Self::NotEmpty => t!("core.filter.not_empty"),
        }
        .to_string()
    }

    /// 为空/非空无需输入值。
    pub fn needs_value(self) -> bool {
        !matches!(self, Self::Empty | Self::NotEmpty)
    }
}

/// 条件之间的连接词(全局统一,避免 AND/OR 混用的优先级歧义)。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Conj {
    #[default]
    And,
    Or,
}

impl Conj {
    pub fn toggled(self) -> Self {
        match self {
            Self::And => Self::Or,
            Self::Or => Self::And,
        }
    }

    pub fn label(self) -> String {
        match self {
            Self::And => t!("core.filter.and"),
            Self::Or => t!("core.filter.or"),
        }
        .to_string()
    }
}

/// 单条筛选条件。`col` 为空串表示尚未选择列(无效,不参与匹配)。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FilterRow {
    pub id: u64,
    pub col: String,
    pub op: FilterOp,
    pub value: String,
    /// JSON 列里的字段路径(在树上点字段生成);为空表示比较整列
    pub path: Vec<PathSeg>,
    /// 被点字段的类型:决定等于 / 大小比较按数值、布尔还是文本(手填的条件为 None)
    pub json_type: Option<Kind>,
}

impl FilterRow {
    /// 有效条件:选了列,且(无需值 或 填了值)。
    pub fn is_active(&self) -> bool {
        !self.col.is_empty() && (!self.op.needs_value() || !self.value.is_empty())
    }
}

/// 单元格是否满足某条件。NULL/空串视为"空";比较类操作走数值感知比较,字符串不区分大小写。
pub fn match_cell(cell: Option<&str>, op: FilterOp, value: &str) -> bool {
    match op {
        FilterOp::Empty => return cell.is_none_or(str::is_empty),
        FilterOp::NotEmpty => return cell.is_some_and(|c| !c.is_empty()),
        _ => {}
    }
    let Some(cell) = cell else {
        return op == FilterOp::Ne; // NULL 不等于任何具体值
    };
    let (lc, lv) = (cell.to_lowercase(), value.to_lowercase());
    match op {
        FilterOp::Contains => lc.contains(&lv),
        FilterOp::Starts => lc.starts_with(&lv),
        FilterOp::Ends => lc.ends_with(&lv),
        FilterOp::Eq => compare_cells(&lc, &lv) == Ordering::Equal,
        FilterOp::Ne => compare_cells(&lc, &lv) != Ordering::Equal,
        FilterOp::Gt => compare_cells(cell, value) == Ordering::Greater,
        FilterOp::Lt => compare_cells(cell, value) == Ordering::Less,
        FilterOp::Gte => compare_cells(cell, value) != Ordering::Less,
        FilterOp::Lte => compare_cells(cell, value) != Ordering::Greater,
        FilterOp::Empty | FilterOp::NotEmpty => unreachable!(),
    }
}

/// JSON 字段条件:按路径取出字段再比较,语义与下推到 PG 的 SQL 一致(见 `sql::build`)。
/// 带类型的等于 / 不等于按类型精确比较(字符串区分大小写,数字按数值,`3` 与 `"3"` 不相等);
/// 其余操作比较 `->>` 取出的文本(JSON null 与缺失的键都当作 NULL)。单元格不是合法 JSON 时视同缺失。
pub fn match_json(cell: Option<&str>, path: &[PathSeg], json_type: Option<Kind>, op: FilterOp, value: &str) -> bool {
    let doc = cell.and_then(|c| json::parse(c).ok());
    let field = doc.as_ref().and_then(|d| d.at(path));
    if let (Some(kind), FilterOp::Eq | FilterOp::Ne) = (json_type, op) {
        if let Some(want) = json::typed_value(kind, value) {
            let hit = field.is_some_and(|f| json_equal(f, &want));
            return if op == FilterOp::Eq { hit } else { !hit };
        }
    }
    match_cell(field.and_then(Node::as_text).as_deref(), op, value)
}

/// 标量按类型相等:数字比数值(`1.0` 等于 `1`),其余按原值。
fn json_equal(a: &Node, b: &Node) -> bool {
    match (a, b) {
        (Node::Number(x), Node::Number(y)) => compare_cells(x, y) == Ordering::Equal,
        _ => a == b,
    }
}

/// 条件集的规范化签名:仅有效条件的(列, 操作符, 去空白后的值)+ 连接词。
/// 用于比较"草稿"与"已应用"是否一致。
pub fn filters_signature(filters: &[FilterRow], conj: Conj) -> Vec<(String, FilterOp, String)> {
    let mut sig: Vec<_> = filters
        .iter()
        .filter(|f| f.is_active())
        .map(|f| {
            let v = if f.op.needs_value() {
                f.value.trim().to_string()
            } else {
                String::new()
            };
            // 路径与字段类型也是条件的一部分:同列不同字段不能算作同一条件
            let col = if f.path.is_empty() {
                f.col.clone()
            } else {
                format!("{}\u{0}{}\u{0}{:?}", f.col, serde_json::to_string(&f.path).unwrap_or_default(), f.json_type)
            };
            (col, f.op, v)
        })
        .collect();
    // 连接词编码进签名尾部
    sig.push((String::new(), FilterOp::Contains, format!("{conj:?}")));
    sig
}

/// 按条件筛出命中行的下标(保持原顺序)。无有效条件时返回全部下标。
pub fn filter_indices(
    rows: &[Vec<Cell>],
    columns: &[String],
    filters: &[FilterRow],
    conj: Conj,
) -> Vec<usize> {
    let active: Vec<(usize, &FilterRow)> = filters
        .iter()
        .filter(|f| f.is_active())
        .map(|f| {
            (
                columns
                    .iter()
                    .position(|c| *c == f.col)
                    .unwrap_or(usize::MAX),
                f,
            )
        })
        .collect();
    if active.is_empty() {
        return (0..rows.len()).collect();
    }
    rows.iter()
        .enumerate()
        .filter(|(_, row)| {
            let mut results = active.iter().map(|(ci, f)| {
                row.get(*ci).is_some_and(|c| {
                    if f.path.is_empty() {
                        match_cell(c.as_deref(), f.op, &f.value)
                    } else {
                        match_json(c.as_deref(), &f.path, f.json_type, f.op, &f.value)
                    }
                })
            });
            match conj {
                Conj::And => results.all(|r| r),
                Conj::Or => results.any(|r| r),
            }
        })
        .map(|(i, _)| i)
        .collect()
}

// ---------------------------------------------------------------- 导出

/// 导出 CSV 时是否防止表格软件执行公式(设置 › 数据与隐私,默认关闭)。由界面偏好在启动和修改时写入。
static CSV_FORMULA_GUARD: AtomicBool = AtomicBool::new(false);

pub fn set_csv_formula_guard(on: bool) {
    CSV_FORMULA_GUARD.store(on, AtomicOrdering::Relaxed);
}

pub fn csv_formula_guard() -> bool {
    CSV_FORMULA_GUARD.load(AtomicOrdering::Relaxed)
}

/// 防公式:以 `= + - @`、制表符或回车开头且不是数字的值前加一个单引号,Excel / Numbers 打开时
/// 按文本显示、不当公式执行;纯数字(如 `-5`)不动。
pub fn csv_guarded(v: &str) -> std::borrow::Cow<'_, str> {
    let formula_like = v.starts_with(['=', '+', '-', '@', '\t', '\r'])
        && v.trim().parse::<f64>().map_or(true, |n| !n.is_finite());
    if formula_like { format!("'{v}").into() } else { v.into() }
}

/// CSV 的一个字段:`guard` 开启时先按 [`csv_guarded`] 处理;含分隔符 / 引号 / 换行的字段用双引号包裹并转义。
/// 开启时含 `;` 的字段也加引号:分号做列表分隔符的区域(德、法等)里 Excel 会在 `;` 处切列,
/// `x;=HYPERLINK(…)` 的后半段就成了一个独立的公式单元格。
pub fn csv_cell(v: &str, guard: bool) -> String {
    let v = if guard { csv_guarded(v) } else { v.into() };
    if v.contains([',', '"', '\n', '\r']) || (guard && v.contains(';')) {
        format!("\"{}\"", v.replace('"', "\"\""))
    } else {
        v.into_owned()
    }
}

/// 查询结果 → CSV(按当前设置决定是否防公式,见 [`csv_cell`])。
pub fn to_csv(columns: &[String], rows: &[&Vec<Cell>]) -> String {
    to_csv_with(columns, rows, csv_formula_guard())
}

pub fn to_csv_with(columns: &[String], rows: &[&Vec<Cell>], guard: bool) -> String {
    let esc = |v: &str| csv_cell(v, guard);
    let mut lines = vec![columns.iter().map(|c| esc(c)).collect::<Vec<_>>().join(",")];
    for row in rows {
        lines.push(
            row.iter()
                .map(|c| esc(c.as_deref().unwrap_or("")))
                .collect::<Vec<_>>()
                .join(","),
        );
    }
    lines.join("\r\n")
}

/// 查询结果 → GFM Markdown 表格。竖线转义,换行压成空格。
pub fn to_markdown(columns: &[String], rows: &[&Vec<Cell>]) -> String {
    fn esc(v: &str) -> String {
        v.replace('|', "\\|")
            .replace("\r\n", " ")
            .replace('\n', " ")
    }
    let mut lines = vec![
        format!(
            "| {} |",
            columns
                .iter()
                .map(|c| esc(c))
                .collect::<Vec<_>>()
                .join(" | ")
        ),
        format!(
            "| {} |",
            columns
                .iter()
                .map(|_| "---")
                .collect::<Vec<_>>()
                .join(" | ")
        ),
    ];
    for row in rows {
        lines.push(format!(
            "| {} |",
            row.iter()
                .map(|c| esc(c.as_deref().unwrap_or("")))
                .collect::<Vec<_>>()
                .join(" | ")
        ));
    }
    lines.join("\n")
}

/// 文本是否是「规范写法」的数字:可选负号、无前导零(`0` / `0.5` 除外)、
/// 不以小数点开头或结尾、无指数,有效数字不超过 15 位(f64 能无损表示)。
/// 只有这样的值导出时才写成数字,`007`、长卡号、`1e5` 之类保持文本原样。
fn plain_number(v: &str) -> Option<f64> {
    let body = v.strip_prefix('-').unwrap_or(v);
    let (int, frac) = match body.split_once('.') {
        Some((i, f)) => (i, Some(f)),
        None => (body, None),
    };
    if int.is_empty() || !int.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    if int.len() > 1 && int.starts_with('0') {
        return None;
    }
    if let Some(f) = frac {
        if f.is_empty() || !f.bytes().all(|b| b.is_ascii_digit()) {
            return None;
        }
    }
    let digits = int.trim_start_matches('0').len() + frac.map_or(0, str::len);
    if digits > 15 {
        return None;
    }
    v.parse().ok()
}

/// 重名列加 `_2`、`_3` 后缀,保证 JSON 对象的键不互相覆盖。
pub(crate) fn unique_keys(columns: &[String]) -> Vec<String> {
    let mut seen = std::collections::HashSet::new();
    columns
        .iter()
        .map(|c| {
            let mut key = c.clone();
            let mut n = 1;
            while !seen.insert(key.clone()) {
                n += 1;
                key = format!("{c}_{n}");
            }
            key
        })
        .collect()
}

/// 查询结果 → JSON 对象数组(带缩进)。NULL 为 null;规范写法的数字写成数字,其余为字符串。
pub fn to_json(columns: &[String], rows: &[&Vec<Cell>]) -> String {
    let keys = unique_keys(columns);
    let items: Vec<serde_json::Value> = rows.iter().map(|row| json_object(&keys, row)).collect();
    serde_json::to_string_pretty(&items).unwrap_or_else(|_| "[]".into())
}

/// 一行 → JSON 对象(键为 [`unique_keys`] 处理过的列名)。
pub(crate) fn json_object(keys: &[String], row: &[Cell]) -> serde_json::Value {
    use serde_json::{Map, Value};
    let mut obj = Map::new();
    for (key, cell) in keys.iter().zip(row.iter()) {
        let v = match cell.as_deref() {
            None => Value::Null,
            Some(s) => plain_number(s)
                .and_then(|_| s.parse::<serde_json::Number>().ok())
                .map(Value::Number)
                .unwrap_or_else(|| Value::String(s.to_string())),
        };
        obj.insert(key.clone(), v);
    }
    Value::Object(obj)
}

/// Excel 一张工作表最多的数据行数(去掉表头一行)。
pub const XLSX_MAX_ROWS: usize = 1_048_575;

/// 查询结果 → Excel(.xlsx)文件内容。首行为加粗的列名并冻结;NULL 留空,
/// 规范写法的数字写成数字,其余为文本;列宽按内容估算(上限 60 个字符)。
pub fn to_xlsx(sheet: &str, columns: &[String], rows: &[&Vec<Cell>]) -> Result<Vec<u8>, String> {
    use rust_xlsxwriter::{Format, Workbook};
    if rows.len() > XLSX_MAX_ROWS {
        return Err(t!("core.err.xlsx_too_many_rows", max = XLSX_MAX_ROWS).to_string());
    }
    let mut book = Workbook::new();
    let ws = book.add_worksheet();
    // 工作表名:最长 31 字符,不能含 []:*?/\
    let name: String = sheet
        .chars()
        .map(|c| if "[]:*?/\\".contains(c) { '_' } else { c })
        .take(31)
        .collect();
    if !name.trim().is_empty() {
        ws.set_name(name).map_err(|e| e.to_string())?;
    }
    let bold = Format::new().set_bold();
    let mut widths: Vec<usize> = columns.iter().map(|c| c.chars().count()).collect();
    for (c, col) in columns.iter().enumerate() {
        ws.write_string_with_format(0, c as u16, col, &bold).map_err(|e| e.to_string())?;
    }
    for (r, row) in rows.iter().enumerate() {
        let r = r as u32 + 1;
        for (c, cell) in row.iter().enumerate() {
            let Some(v) = cell.as_deref() else { continue };
            match plain_number(v) {
                Some(n) => ws.write_number(r, c as u16, n),
                // 单元格文本上限 32767 字符
                None => ws.write_string(r, c as u16, v.chars().take(32767).collect::<String>()),
            }
            .map_err(|e| e.to_string())?;
            if let Some(w) = widths.get_mut(c) {
                *w = (*w).max(v.chars().count());
            }
        }
    }
    for (c, w) in widths.iter().enumerate() {
        ws.set_column_width(c as u16, (*w).clamp(4, 60) as f64 + 2.0)
            .map_err(|e| e.to_string())?;
    }
    ws.set_freeze_panes(1, 0).map_err(|e| e.to_string())?;
    book.save_to_buffer().map_err(|e| e.to_string())
}

/// 本地时间格式化成文件名友好的 `YYYYMMDD_HHmmss`。
pub fn file_timestamp() -> String {
    chrono::Local::now().format("%Y%m%d_%H%M%S").to_string()
}

// ---------------------------------------------------------------- 单元格样式

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Align {
    Left,
    Right,
    Center,
}

fn is_numeric_type(t: &str) -> bool {
    [
        "int", "serial", "numeric", "decimal", "real", "double", "float", "money",
    ]
    .iter()
    .any(|k| t.contains(k))
}

/// 按类型推断列对齐(表头与单元格共用)。
pub fn col_align(data_type: Option<&str>) -> Align {
    let t = data_type.unwrap_or("").to_lowercase();
    if t.contains("bool") {
        Align::Center
    } else if is_numeric_type(&t) {
        Align::Right
    } else {
        Align::Left
    }
}

/// 单元格的灰阶档位(Datum 灰阶三档 + 单一语义色)。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CellTier {
    /// 主值(文本)
    Strong,
    /// 软值(enum、bool-true、默认)
    Normal,
    /// 次级(数字、时间、bool-false)
    Dim,
    /// 不透明哈希块(uuid/bytea)
    Hash,
    /// 凹陷(NULL、0001- 空时间戳)
    Null,
    /// 语义色(红)。bool-false 已改用中性的 Dim:红色在产品里表示 prod / 错误 / 断开,
    /// 用来表示「假」容易误读;保留变体只为不破坏绑定层的映射,classify_cell 不再产出
    Negative,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CellStyle {
    pub tier: CellTier,
    pub mono: bool,
}

pub fn classify_cell(value: Option<&str>, data_type: Option<&str>) -> CellStyle {
    let Some(value) = value else {
        return CellStyle {
            tier: CellTier::Null,
            mono: true,
        };
    };
    let t = data_type.unwrap_or("").to_lowercase();
    if t.contains("bool") || value == "true" || value == "false" {
        // SQLite / MySQL 的布尔列存的是 1 / 0
        let truthy = ["true", "t", "1"].iter().any(|k| value.eq_ignore_ascii_case(k));
        return CellStyle {
            tier: if truthy { CellTier::Normal } else { CellTier::Dim },
            mono: true,
        };
    }
    let looks_numeric = {
        let v = value.strip_prefix('-').unwrap_or(value);
        let mut parts = v.splitn(2, '.');
        let int = parts.next().unwrap_or("");
        let frac = parts.next();
        !int.is_empty()
            && int.bytes().all(|b| b.is_ascii_digit())
            && frac.is_none_or(|f| !f.is_empty() && f.bytes().all(|b| b.is_ascii_digit()))
    };
    if is_numeric_type(&t) || looks_numeric {
        return CellStyle {
            tier: CellTier::Dim,
            mono: true,
        };
    }
    if t.contains("time") || t.contains("date") {
        let tier = if value.starts_with("0001-") {
            CellTier::Null
        } else {
            CellTier::Dim
        };
        return CellStyle { tier, mono: true };
    }
    if t.contains("uuid") || t.contains("bytea")
    {
        return CellStyle {
            tier: CellTier::Hash,
            mono: true,
        };
    }
    if ["char", "text", "citext", "name", "string"]
        .iter()
        .any(|k| t.contains(k))
    {
        return CellStyle {
            tier: CellTier::Strong,
            mono: false,
        };
    }
    CellStyle {
        tier: CellTier::Normal,
        mono: false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn col(vals: &[&str]) -> Vec<Vec<Cell>> {
        vals.iter().map(|v| vec![Some(v.to_string())]).collect()
    }

    fn sorted(vals: &[&str], descending: bool) -> Vec<String> {
        sort_rows(&col(vals), 0, descending).into_iter().map(|r| r[0].clone().unwrap()).collect()
    }

    /// 数字与文本混排:数字统一在前。以前的规则会成环,标准库排序直接 panic。
    #[test]
    fn sort_mixed_numbers_and_text_is_total_order() {
        assert_eq!(sorted(&["9a", "10", "abc", "9", ""], false), ["9", "10", "", "9a", "abc"]);
        assert_eq!(sorted(&["9a", "10", "abc", "9"], true), ["abc", "9a", "10", "9"]);
        let mut seed = 12345u64;
        let mut next = || {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            seed
        };
        for _ in 0..200 {
            let rows: Vec<Vec<Cell>> = (0..500)
                .map(|_| {
                    let x = next() % 2000;
                    vec![Some(match next() % 5 {
                        0 => format!("{x}a"),
                        1 => ["NaN", "inf", "-inf", "1e400", "-0", " 7 ", "1e-400"][(x % 7) as usize].into(),
                        _ => x.to_string(),
                    })]
                })
                .collect();
            assert_eq!(sort_order(&rows, 0, false).len(), 500);
        }
    }

    /// 超过 2^53 的相邻大整数按原文精确比较;写法不同但数值相同的仍算相等。
    #[test]
    fn sort_large_adjacent_integers_exactly() {
        assert_eq!(
            sorted(&["9007199254740993", "9007199254740992", "9007199254740994", "-9007199254740993", "-9007199254740992"], false),
            ["-9007199254740993", "-9007199254740992", "9007199254740992", "9007199254740993", "9007199254740994"]
        );
        assert_eq!(compare_cells("9007199254740993", "9007199254740993.0"), Ordering::Equal);
        assert_eq!(compare_cells("9007199254740993", "9.007199254740992e15"), Ordering::Greater);
        for (a, b) in [("1.0", "1"), ("100", "1e2"), ("0.5", ".50"), ("-0", "0"), ("0012", "12"), ("+3", "3")] {
            assert_eq!(compare_cells(a, b), Ordering::Equal, "{a} {b}");
        }
        assert_eq!(compare_cells("0.10000000000000000001", "0.1"), Ordering::Greater);
        assert_eq!(compare_cells("1e400", "inf"), Ordering::Less);
    }

    /// 数字(含前后空白、科学计数)按数值排在前,文本与 NaN 按字典序在后,NULL 最后。
    #[test]
    fn sort_order_groups_numbers_text_null() {
        let vals = ["10", " 2 ", "abc", "", "1e3", "-5", "0010", "b", "  ", "3.5", "NaN", "Ab"];
        let rows: Vec<Vec<Cell>> = vals.iter().map(|v| vec![Some(v.to_string())]).chain([vec![None]]).collect();
        assert_eq!(sort_order(&rows, 0, false), [5, 1, 9, 0, 6, 4, 3, 8, 11, 10, 2, 7, 12]);
        assert_eq!(sort_order(&rows, 0, true), [7, 2, 10, 11, 8, 3, 4, 0, 6, 9, 1, 5, 12]);
    }

    fn s(v: &str) -> Cell {
        Some(v.to_string())
    }

    #[test]
    fn numeric_aware_sort_with_nulls_last() {
        let rows = vec![vec![s("10")], vec![None], vec![s("9")], vec![s("100")]];
        let asc = sort_rows(&rows, 0, false);
        assert_eq!(
            asc,
            vec![vec![s("9")], vec![s("10")], vec![s("100")], vec![None]]
        );
        let desc = sort_rows(&rows, 0, true);
        assert_eq!(desc.last().unwrap(), &vec![None]);
        assert_eq!(desc[0], vec![s("100")]);
    }

    #[test]
    fn filters_and_or() {
        let columns = vec!["name".to_string(), "age".to_string()];
        let rows = vec![
            vec![s("Alice"), s("30")],
            vec![s("bob"), s("25")],
            vec![None, s("40")],
        ];
        let f = |id, col: &str, op, v: &str| FilterRow {
            id,
            col: col.into(),
            op,
            value: v.into(),
            path: vec![],
            json_type: None,
        };
        let and = filter_indices(
            &rows,
            &columns,
            &[
                f(1, "name", FilterOp::Contains, "b"),
                f(2, "age", FilterOp::Gt, "26"),
            ],
            Conj::And,
        );
        assert!(and.is_empty());
        let or = filter_indices(
            &rows,
            &columns,
            &[
                f(1, "name", FilterOp::Contains, "b"),
                f(2, "age", FilterOp::Gt, "26"),
            ],
            Conj::Or,
        );
        assert_eq!(or, vec![0, 1, 2]);
        let empty = filter_indices(
            &rows,
            &columns,
            &[f(1, "name", FilterOp::Empty, "")],
            Conj::And,
        );
        assert_eq!(empty, vec![2]);
        // 无效条件(没选列 / 没填值)不参与
        assert_eq!(
            filter_indices(&rows, &columns, &[f(1, "", FilterOp::Eq, "x")], Conj::And).len(),
            3
        );
    }

    #[test]
    fn null_is_not_equal_to_values() {
        assert!(match_cell(None, FilterOp::Ne, "x"));
        assert!(!match_cell(None, FilterOp::Eq, "x"));
        assert!(match_cell(Some("ABC"), FilterOp::Eq, "abc"));
    }

    #[test]
    fn signature_ignores_ids_and_whitespace() {
        let a = vec![FilterRow {
            id: 1,
            col: "a".into(),
            op: FilterOp::Eq,
            value: " x ".into(),
            path: vec![],
            json_type: None,
        }];
        let b = vec![FilterRow {
            id: 9,
            col: "a".into(),
            op: FilterOp::Eq,
            value: "x".into(),
            path: vec![],
            json_type: None,
        }];
        assert_eq!(
            filters_signature(&a, Conj::And),
            filters_signature(&b, Conj::And)
        );
        assert_ne!(
            filters_signature(&a, Conj::And),
            filters_signature(&b, Conj::Or)
        );
    }

    #[test]
    fn json_path_filters_match_like_server() {
        let k = |s: &str| PathSeg::Key(s.into());
        let doc = r#"{"a": {"n": 3, "s": "Paid", "ok": true, "z": null, "ns": "3"}, "tags": ["x", "y"]}"#;
        let m = |path: &[PathSeg], ty, op, v: &str| match_json(Some(doc), path, ty, op, v);
        use FilterOp::*;
        // 带类型的等于:数字按数值,字符串区分大小写,`3` 与 `"3"` 不相等
        assert!(m(&[k("a"), k("n")], Some(Kind::Number), Eq, "3.0"));
        assert!(!m(&[k("a"), k("ns")], Some(Kind::Number), Eq, "3"));
        assert!(m(&[k("a"), k("s")], Some(Kind::String), Eq, "Paid"));
        assert!(!m(&[k("a"), k("s")], Some(Kind::String), Eq, "paid"));
        assert!(m(&[k("a"), k("ok")], Some(Kind::Bool), Eq, "true"));
        assert!(m(&[k("a"), k("z")], Some(Kind::Null), Eq, ""));
        // 缺失的键:不等于成立,等于不成立
        assert!(m(&[k("a"), k("nope")], Some(Kind::String), Ne, "x"));
        assert!(!m(&[k("a"), k("nope")], Some(Kind::String), Eq, "x"));
        // 其余操作比较 ->> 文本
        assert!(m(&[k("a"), k("n")], Some(Kind::Number), Gt, "2"));
        assert!(m(&[k("a"), k("s")], Some(Kind::String), Contains, "ai"));
        assert!(m(&[k("tags"), PathSeg::Index(1)], None, Eq, "Y"));
        assert!(m(&[k("a"), k("z")], None, Empty, ""));
        // 数字类型配非数字的值:退回文本比较
        assert!(!m(&[k("a"), k("n")], Some(Kind::Number), Eq, "abc"));
        // 不是 JSON 的单元格 / NULL:视同缺失
        assert!(match_json(Some("oops"), &[k("a")], None, Empty, ""));
        assert!(match_json(None, &[k("a")], Some(Kind::Number), Ne, "1"));

        let columns = vec!["doc".to_string()];
        let rows = vec![vec![Some(doc.to_string())], vec![Some(r#"{"a":{"n":4}}"#.to_string())]];
        let f = FilterRow { id: 1, col: "doc".into(), op: Eq, value: "4".into(), path: vec![k("a"), k("n")], json_type: Some(Kind::Number) };
        assert_eq!(filter_indices(&rows, &columns, std::slice::from_ref(&f), Conj::And), vec![1]);
        // 签名里带上路径:同列不同字段的条件不相同
        let g = FilterRow { path: vec![k("a"), k("s")], ..f.clone() };
        assert_ne!(filters_signature(&[f], Conj::And), filters_signature(&[g], Conj::And));
    }

    #[test]
    fn csv_formula_guard_prefixes_only_formula_like_text() {
        let cols = vec!["=hdr".to_string()];
        let r1 = vec![Some("=HYPERLINK(\"http://x\",\"y\")".to_string()), Some("-5".into()), Some("+1.5e3".into())];
        let r2 = vec![Some("@SUM(A1)".into()), Some("-inf".into()), Some("\tcmd".into())];
        let r3 = vec![Some("a=b".into()), Some("x;=1+1".into()), Some("-- note".into())];
        let rows = [&r1, &r2, &r3];
        assert_eq!(
            to_csv_with(&cols, &rows, true),
            "'=hdr\r\n\"'=HYPERLINK(\"\"http://x\"\",\"\"y\"\")\",-5,+1.5e3\r\n'@SUM(A1),'-inf,'\tcmd\r\na=b,\"x;=1+1\",'-- note"
        );
        // 默认关闭:原样导出
        assert_eq!(to_csv_with(&cols, &rows[..1], false), "=hdr\r\n\"=HYPERLINK(\"\"http://x\"\",\"\"y\"\")\",-5,+1.5e3");
    }

    #[test]
    fn csv_and_markdown_escape() {
        let cols = vec!["a".to_string(), "b".to_string()];
        let r1 = vec![s("x,y"), s("say \"hi\"")];
        let r2 = vec![None, s("a|b\nc")];
        let rows = vec![&r1, &r2];
        assert_eq!(
            to_csv(&cols, &rows),
            "a,b\r\n\"x,y\",\"say \"\"hi\"\"\"\r\n,\"a|b\nc\""
        );
        assert_eq!(
            to_markdown(&cols, &rows),
            "| a | b |\n| --- | --- |\n| x,y | say \"hi\" |\n|  | a\\|b c |"
        );
    }

    #[test]
    fn only_plain_numbers_are_numeric() {
        for v in ["0", "-3", "42", "3.14", "-0.5", "123456789012345"] {
            assert!(plain_number(v).is_some(), "{v}");
        }
        for v in ["007", "1e5", ".5", "5.", "+1", "1234567890123456", "12a", "", "-", "NaN"] {
            assert!(plain_number(v).is_none(), "{v}");
        }
    }

    #[test]
    fn json_export_keeps_nulls_and_dedupes_keys() {
        let cols = vec!["id".to_string(), "name".to_string(), "id".to_string()];
        let r1 = vec![s("1"), s("007"), None];
        let rows = vec![&r1];
        let v: serde_json::Value = serde_json::from_str(&to_json(&cols, &rows)).unwrap();
        assert_eq!(v, serde_json::json!([{ "id": 1, "name": "007", "id_2": null }]));
        assert_eq!(to_json(&cols, &[]), "[]");
    }

    #[test]
    fn xlsx_export_is_a_zip() {
        let cols = vec!["a".to_string(), "b".to_string()];
        let r1 = vec![s("1.5"), s("text")];
        let r2 = vec![None, s("x")];
        let bytes = to_xlsx("orders:2024/[x]", &cols, &[&r1, &r2]).unwrap();
        assert_eq!(&bytes[..2], b"PK");
    }

    #[test]
    fn classifies_cells() {
        assert_eq!(classify_cell(None, None).tier, CellTier::Null);
        // 布尔:真为软值,假为中性的次级灰(不用红色);SQLite / MySQL 的 1 / 0 同样认
        assert_eq!(
            classify_cell(Some("false"), Some("boolean")).tier,
            CellTier::Dim
        );
        assert_eq!(classify_cell(Some("true"), Some("boolean")).tier, CellTier::Normal);
        assert_eq!(classify_cell(Some("1"), Some("BOOLEAN")).tier, CellTier::Normal);
        assert_eq!(classify_cell(Some("0"), Some("BOOLEAN")).tier, CellTier::Dim);
        assert_eq!(classify_cell(Some("-3.5"), None).tier, CellTier::Dim);
        assert_eq!(
            classify_cell(Some("0001-01-01"), Some("timestamp")).tier,
            CellTier::Null
        );
        assert_eq!(
            classify_cell(Some("abc"), Some("varchar(10)")),
            CellStyle {
                tier: CellTier::Strong,
                mono: false
            }
        );
        assert_eq!(col_align(Some("BIGINT")), Align::Right);
    }

    #[test]
    fn sort_order_returns_stable_permutation_with_nulls_last() {
        let rows = vec![
            vec![Some("b".to_string())],
            vec![None],
            vec![Some("a".to_string())],
            vec![Some("b".to_string())],
        ];
        assert_eq!(sort_order(&rows, 0, false), vec![2, 0, 3, 1]);
        assert_eq!(sort_order(&rows, 0, true), vec![0, 3, 2, 1]);
        let sorted = sort_rows(&rows, 0, false);
        let by_order: Vec<_> = sort_order(&rows, 0, false)
            .into_iter()
            .map(|i| rows[i].clone())
            .collect();
        assert_eq!(sorted, by_order);
    }
}
