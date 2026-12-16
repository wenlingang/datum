#!/usr/bin/env bash
# script/split-notes.sh 的测试:bash script/split-notes.test.sh(CI 的 test job 里也跑)。
set -euo pipefail
HERE=$(cd "$(dirname "$0")" && pwd)
TMP=$(mktemp -d)
trap 'rm -rf "$TMP"' EXIT
fail() { echo "✗ $*" >&2; exit 1; }

# 夹具:v0.2.7 的 tag 说明(英文段 + 中文段)
cat > "$TMP/notes.md" <<'EOF'
Datum 0.2.7

- Results grid: drag to select a range of cells (or Shift-click / Shift+arrows) and copy it as tab-separated text that pastes straight into a spreadsheet. Copies always use the displayed value, so masked columns stay masked
- SQL editor: snippet completions with placeholders (SELECT, INSERT, UPDATE, DELETE, WITH, JOIN … ON, CASE WHEN …), dialect-specific CREATE TABLE and upsert for PostgreSQL, MySQL and SQLite; after UPDATE or INSERT INTO a known table the columns are filled in. Press Tab to move between placeholders
- Settings: a new Keyboard Shortcuts section to rebind app and editor shortcuts, with conflict checks and reset to default
- Result columns size to their content, and text columns share the remaining width
- Redis forms (add item, TTL, rename) focus the first field when they open
- Built on NSH 0.9: faster large lists and editors, lower memory use
- Fixes: copying a whole row with the copy shortcut no longer copies the original value of a masked cell

Datum 0.2.7
- 结果表格:拖选单元格区域(或 Shift 点击 / Shift + 方向键扩选)后复制成制表符分隔的文本,可直接粘贴进电子表格;复制的是显示值,脱敏列不会带出原值
- SQL 编辑器:补全新增带占位符的代码片段(SELECT、INSERT、UPDATE、DELETE、WITH、JOIN … ON、CASE WHEN …),建表与 UPSERT 按 PostgreSQL / MySQL / SQLite 方言区分;UPDATE、INSERT INTO 已知表时自动列出列名,Tab 在占位符之间跳转
- 设置:新增「快捷键」分区,可改绑应用与编辑器快捷键,冲突时提示,可恢复默认
- 结果列宽按内容自适应,文本列分掉剩余宽度铺满结果区
- Redis 表单(增改元素、TTL、重命名)打开即聚焦第一个输入框
- 升级到 NSH 0.9:大列表和编辑器更快,内存占用更低
- 修复:选中整行按复制快捷键时,脱敏单元格不再复制出原值
EOF

# 两段说明拆成 en 与 zh
"$HERE/split-notes.sh" "$TMP/notes.md" "$TMP/out"
head -1 "$TMP/out/en.md" | grep -q '^- Results grid: drag to select' || fail "en.md 首行不对: $(head -1 "$TMP/out/en.md")"
! grep -q '^Datum 0.2.7$' "$TMP/out/en.md" || fail "en.md 还带着标题行"
head -1 "$TMP/out/zh.md" | grep -q '^- 结果表格' || fail "zh.md 首行不对: $(head -1 "$TMP/out/zh.md")"
! grep -q 'Results grid' "$TMP/out/zh.md" || fail "zh.md 混进了英文段"
[ -z "$(tail -c1 "$TMP/out/en.md" | tr -d '\n')" ] || fail "en.md 末尾缺换行"
echo "✓ 两段说明拆成 en 与 zh"

# 单段说明报错:退出码 1、stderr 非空、不生成文件
awk 'NR > 1 && /^Datum /{exit} {print}' "$TMP/notes.md" > "$TMP/one.md"
if "$HERE/split-notes.sh" "$TMP/one.md" "$TMP/out1" 2> "$TMP/err"; then fail "单段说明没有报错"; fi
[ -s "$TMP/err" ] || fail "单段说明报错时 stderr 为空"
[ ! -e "$TMP/out1/en.md" ] || fail "单段说明仍生成了文件"
echo "✓ 单段说明报错"
