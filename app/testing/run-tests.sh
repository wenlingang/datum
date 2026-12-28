#!/bin/sh
# 在临时配置目录里跑全部测试(绝不碰用户真实配置与数据库)。
#   app/testing/run-tests.sh            # 全部
#   app/testing/run-tests.sh tab        # 只跑某一块:workspace | tab | dialogs | chat | rust
#   app/testing/run-tests.sh core       # 核心(CI 用):rust + 查询/表浏览 + 快捷键 + 连接表单等对话框
#   app/testing/run-tests.sh native     # 真实窗口里的输入测试(开原生窗口,不在 all 里):快速连续输入不乱序
# 每块测试各自的夹具:
#   workspace:两个 SQLite 连接(c-roastery 带 9 张表、c-shop)
#   tab      :一个 SQLite 连接(dev-sqlite),数据来自 roastery-seed.sql
#   dialogs  :空配置 + test.db
#   chat     :空配置(AI 与连接都是测试替身)
# 覆盖率(可选,默认不收集):COVERAGE=1 时每次无头 nsh test 都加 --coverage,
#   COVERAGE=1 app/testing/run-tests.sh tab
# nsh test 每次运行都会覆盖 .nsh/coverage/lcov.info,所以每次运行后另存为 .nsh/coverage/runs/<名称>.info,
# 结束时拼成 .nsh/coverage/all.info(同一源文件会出现多条记录,genhtml / lcov -a 读取时会合并)。
# native 与 rust 不收集(--coverage 仅限无头运行、只统计 TS/TSX)。
set -eu
HERE=$(cd "$(dirname "$0")" && pwd)
APP=$(dirname "$HERE")
ROOT=$(mktemp -d "${TMPDIR:-/tmp}/datum-test.XXXXXX")
trap 'rm -rf "$ROOT"' EXIT
cd "$APP"
ONLY=${1:-all}
# core = 核心流程:不跑外壳界面(workspace)与 AI 面板(chat)
want() { [ "$ONLY" = all ] || [ "$ONLY" = "$1" ] || { [ "$ONLY" = core ] && case $1 in rust|tab|erd|dialogs) true;; *) false;; esac; }; }
FAILED=0
COV=${COVERAGE:-}
[ -n "$COV" ] && [ "$COV" != 0 ] || COV=
if [ -n "$COV" ]; then rm -rf .nsh/coverage/runs .nsh/coverage/all.info; mkdir -p .nsh/coverage/runs; fi

# ER 图测试库:customers ← orders ← order_items(物理外键),order_items.product_id 按命名推断,products 15 列
ERD_SCHEMA="create table customers(id integer primary key, name text); create table orders(id integer primary key, customer_id int references customers(id), total real); create table order_items(id integer primary key, order_id int references orders(id), product_id int, qty int); create table products(id integer primary key, c2 text, c3 text, c4 text, c5 text, c6 text, c7 text, c8 text, c9 text, c10 text, c11 text, c12 text, c13 text, c14 text, c15_last text); create table notes(id integer primary key, body text);"

conn() { # id name file
  printf '{"id":"%s","name":"%s","kind":"sqlite","env":"local","host":"","port":0,"user":"","database":"","filePath":"%s","sslMode":"disable"}' "$1" "$2" "$3"
}

run() { # 名称 配置目录 测试文件
  echo "==> $1"
  if [ -z "$COV" ]; then DATUM_CONFIG_DIR="$2" nsh test "$3" || FAILED=1; return; fi
  rm -f .nsh/coverage/lcov.info
  DATUM_CONFIG_DIR="$2" nsh test --coverage "$3" || FAILED=1
  [ ! -f .nsh/coverage/lcov.info ] || cp .nsh/coverage/lcov.info ".nsh/coverage/runs/$1.info"
}

if want rust; then
  echo "==> rust"
  (cd native && cargo test --lib -q) || FAILED=1
fi

if want workspace; then
  D="$ROOT/workspace"; mkdir -p "$D"
  sqlite3 "$D/roastery.db" "create table addresses(id integer primary key, city text); create table categories(id integer primary key, name text); create table customers(id integer primary key, name text, email text); create table order_items(id integer primary key, order_id int, product_id int, quantity int); create table orders(id integer primary key, customer_id int); create table payments(id integer primary key, amount real); create table products(id integer primary key, name text, country text); create table reviews(id integer primary key, product_id int, rating real); create table subscriptions_with_a_really_long_table_name_suffix(id integer primary key); insert into products(name,country) values('Boquete','Panama'),('Nyeri','Kenya'); insert into categories(name) values('beans'); create view v_kenya as select name from products where country = 'Kenya'; create trigger trg_review after insert on reviews begin update products set name = name where id = new.product_id; end;"
  sqlite3 "$D/shop.db" "create table items(id integer primary key, title text); insert into items(title) values('a');"
  printf '[%s,%s]\n' "$(conn c-roastery roastery "$D/roastery.db")" "$(conn c-shop shop "$D/shop.db")" > "$D/connections.json"
  run workspace "$D" workspace/Workspace.test.tsx
  # 演示模式与连接的「数据与隐私」:同一套夹具(customers 表有 email 列)
  run workspace-privacy "$D" workspace/privacy.test.tsx
  # 自定义快捷键:会改 ui_prefs.json,用独立的配置目录(同样两个连接)
  K="$ROOT/keymap"; mkdir -p "$K"
  cp "$D/roastery.db" "$D/shop.db" "$K/"
  printf '[%s,%s]\n' "$(conn c-roastery roastery "$K/roastery.db")" "$(conn c-shop shop "$K/shop.db")" > "$K/connections.json"
  run workspace-keymap "$K" workspace/keymap.test.tsx
  # 连接异常提示:两个假的 PG 连接(原生的连接 / 表清单 / 探测在测试里用替身,不连真实服务)
  C="$ROOT/connection"; mkdir -p "$C"
  pconn() { printf '{"id":"%s","name":"%s","kind":"pg","env":"local","host":"127.0.0.1","port":1,"user":"u","database":"d","sslMode":"disable"}' "$1" "$2"; }
  printf '[%s,%s]\n' "$(pconn c-a a)" "$(pconn c-b b)" > "$C/connections.json"
  run workspace-connection "$C" workspace/connection.test.tsx
  # 长任务完成提示:两个假的 PG 连接(原生用替身)+ 一个真实的 SQLite(慢查询、停止要真的在原生侧执行)
  N="$ROOT/task-notify"; mkdir -p "$N"
  sqlite3 "$N/slow.db" "create table t(x int);"
  printf '[%s,%s,%s]\n' "$(pconn c-a a)" "$(pconn c-b b)" "$(conn c-s slow "$N/slow.db")" > "$N/connections.json"
  run workspace-task-notify "$N" workspace/task-notify.test.tsx
  # 关闭 / 退出前的确认:用同一套夹具里的 SQLite
  run workspace-close-guard "$N" workspace/close-guard.test.tsx
  # 新版本提示:更新模块用测试替身;会写 ui_prefs.json(跳过的版本),用独立的配置目录
  U="$ROOT/update"; mkdir -p "$U"
  cp "$D/roastery.db" "$D/shop.db" "$U/"
  printf '[%s,%s]\n' "$(conn c-roastery roastery "$U/roastery.db")" "$(conn c-shop shop "$U/shop.db")" > "$U/connections.json"
  run workspace-update "$U" workspace/update.test.tsx
  # SQLite 改表结构:独立的库(带索引、视图与一行外键违规数据),跑完核对文件里的结果
  D="$ROOT/alter"; mkdir -p "$D"
  sqlite3 "$D/alter.db" "create table products(id integer primary key, name text not null, country text, price real); create index products_country on products(country); insert into products(name,country,price) values('Boquete','Panama',12),('Nyeri','Kenya',9); create view v_kenya as select name from products where country = 'Kenya'; create table order_items(id integer primary key, product_id int, qty int); insert into order_items values(1,1,2),(2,99,1);"
  printf '[%s]\n' "$(conn c-alter alter "$D/alter.db")" > "$D/connections.json"
  run workspace-alter "$D" workspace/alter-sqlite.test.tsx
  [ "$(sqlite3 "$D/alter.db" "select count(*) from products where country is not null; select name from v_kenya; select count(*) from sqlite_master where name = 'products_country'; select count(*) from pragma_foreign_key_list('line_items'); select count(*) from line_items")" = "$(printf '2\nNyeri\n1\n0\n2')" ] \
    || { echo "alter: 数据、视图、索引或外键回滚不符合预期"; FAILED=1; }
  # 数据对比:两个 SQLite 库里的同名表(各类差异各一行),再加一张没有键的表
  D="$ROOT/ddiff"; mkdir -p "$D"
  sqlite3 "$D/src.db" "create table items(id integer primary key, name text, qty int, price real, data blob); insert into items values(1,'beans',1,1.0,x'ff00'),(2,'cups',2,2.5,x'01'),(3,'filters',3,3,null),(4,'grinder',4,40,x'02'),(5,'kettle',5,25,x'03'); create table nopk(a int, b text); insert into nopk values(1,'x');"
  sqlite3 "$D/dst.db" "create table items(id integer primary key, name text, qty int, price real, data blob); insert into items values(1,'beans',1,1,x'ff00'),(2,'cups ',2,2.5,x'01'),(3,'filters',null,3,null),(5,'kettle',5,25,x'03'),(6,'scale',6,15,null); create table nopk(a int, b text);"
  printf '[%s,%s]\n' "$(conn c-src src "$D/src.db")" "$(conn c-dst dst "$D/dst.db")" > "$D/connections.json"
  run workspace-ddiff "$D" tab/data-diff.test.tsx
  # 跨库迁移:源库两张有外键的表 + 一张独立的表;目标库已有一张 orders(列不同);第三个连接是 staging
  D="$ROOT/xfer"; mkdir -p "$D"
  sqlite3 "$D/src.db" "create table customers(id integer primary key, name text not null, email text unique); insert into customers values(1,'Ada','ada@x'),(2,'Bo',null),(3,'Cy','cy@x');
    create table orders(id integer primary key, customer_id int not null references customers(id), total numeric(10,2) not null default 0); insert into orders values(1,1,9.5),(2,3,20);
    create table notes(id integer primary key, body text, data blob); insert into notes values(1,'hello',x'00ff'),(2,null,null);"
  sqlite3 "$D/dst.db" "create table orders(id integer primary key, total real, extra text default 'x'); insert into orders values(100,1,'keep');"
  sqlite3 "$D/stg.db" "create table unrelated(x int);"
  printf '[%s,%s,%s]\n' "$(conn c-src src "$D/src.db")" "$(conn c-dst dst "$D/dst.db")" "$(conn c-stg stg "$D/stg.db" | sed 's/"env":"local"/"env":"staging"/')" > "$D/connections.json"
  run workspace-xfer "$D" tab/transfer.test.tsx
  [ "$(sqlite3 "$D/dst.db" "select count(*) from customers; select quote(data) from notes order by id; select count(*) from orders; select type from pragma_table_info('customers') where name = 'name'" | tr '\n' ' ')" = "3 X'00FF' NULL 1 TEXT " ] \
    && [ "$(sqlite3 "$D/stg.db" "select count(*) from customers; select type from pragma_table_info('customers') where name = 'name'" | tr '\n' ' ')" = "3 VARCHAR(80) " ] \
    || { echo "xfer: 目标库里的数据或结构不符合预期"; FAILED=1; }
  # 生成测试数据:外键、唯一、CHECK 清单、成对时间列;跑完核对库里的约束
  D="$ROOT/testdata"; mkdir -p "$D"
  sqlite3 "$D/td.db" "create table categories(id integer primary key, name text not null unique); insert into categories(name) values('Beans'),('Gear');
    create table products(id integer primary key, category_id integer not null references categories(id), sku varchar(12) not null unique, name text not null, price numeric(8,2) check (price >= 0), status text not null check (status in ('active','draft','archived')), email text, created_at text, updated_at text);
    insert into products(category_id, sku, name, price, status) values(1,'SKU-1','Boquete',12,'active'),(2,'SKU-2','Grinder',99,'draft'),(1,'SKU-3','Nyeri',9,'active');
    create table empty_parent(id integer primary key); create table orphan(id integer primary key, p_id integer not null references empty_parent(id));
    create table notes(id integer primary key, body text);"
  printf '[%s]\n' "$(conn c-td testdata "$D/td.db")" > "$D/connections.json"
  # 「让 AI 推断各列」:假服务固定回一段生成器建议;请求里只能有表结构,不能有行数据
  printf '%s' '{"columns":[{"name":"sku","generator":"text","minLen":10,"maxLen":10},{"name":"price","generator":"decimal","min":5,"max":50},{"name":"status","generator":"pickList","values":["active","bogus"]},{"name":"ghost","generator":"email"}],"note":"ok"}' > "$D/reply.txt"
  python3 "$HERE/ai-mock.py" "$D/reply.txt" "$D/requests.log" "$D/port" & MOCK=$!
  for _ in 1 2 3 4 5 6 7 8 9 10; do [ -s "$D/port" ] && break; sleep 0.2; done
  printf '{"providers":[{"id":"mock","name":"Mock","protocol":"openai","baseUrl":"http://127.0.0.1:%s","apiKey":"sk-test","enabled":true,"models":[{"id":"mock-model","enabled":true}]}],"current":{"providerId":"mock","model":"mock-model"}}' "$(cat "$D/port")" > "$D/ai_settings.json"
  run workspace-testdata "$D" workspace/testdata-sqlite.test.tsx
  kill $MOCK 2>/dev/null || true
  grep -q 'CREATE TABLE' "$D/requests.log" || { echo "testdata ai: 请求里没有建表语句"; FAILED=1; }
  if grep -q 'Boquete\|Grinder' "$D/requests.log"; then echo "testdata ai: 不应发送行数据"; FAILED=1; fi
  grep -q '"source":"testdata"' "$D/journal/c-td.jsonl" 2>/dev/null || { echo "testdata: 插入应记进写操作记录"; FAILED=1; }
  [ "$(sqlite3 "$D/td.db" "select count(*) from products; select count(distinct sku) from products; select count(*) from products p left join categories c on c.id = p.category_id where c.id is null; select count(*) from products where status not in ('active','draft','archived') or price < 0 or length(sku) > 12 or updated_at < created_at; select count(*) from categories; select count(*) from orphan")" = "$(printf '53\n53\n0\n0\n2\n0')" ] \
    || { echo "testdata: 行数、唯一、外键或 CHECK 不符合预期"; FAILED=1; }
fi

if want tab; then
  D="$ROOT/tab"; mkdir -p "$D"
  sqlite3 "$D/roastery.db" < "$HERE/roastery-seed.sql"
  printf '[%s]\n' "$(conn dev-sqlite roastery "$D/roastery.db")" > "$D/connections.json"
  run tab "$D" tab/tab.test.tsx
  run tab-keys "$D" tab/keys.test.tsx
  run tab-exec-stop "$D" tab/exec-stop.test.tsx
  run tab-grid-width "$D" tab/grid-width.test.tsx
  run tab-unit "$D" tab/placeholders.test.ts
  run tab-unit-privacy "$D" store/privacy.test.ts
  run tab-unit-native "$D" lib/native.test.ts
  run tab-data-safety "$D" tab/data-safety.test.tsx
  # 敏感数据遮罩:同一份库加一张客户表,连接的遮罩打开(本地连接默认不遮罩)
  D="$ROOT/tab-mask"; mkdir -p "$D"
  sqlite3 "$D/roastery.db" < "$HERE/roastery-seed.sql"
  sqlite3 "$D/roastery.db" "create table customers(id integer primary key, name text, email text, phone text, password text, tier text);
    insert into customers(name,email,phone,password,tier) values
      ('Alice','alice@example.com','13812345678','hunter2','gold'),
      ('Bob','bob@example.org','13987654321','pa55word','basic'),
      ('Carol','carol@example.net','15011112222','s3cret!','basic');"
  printf '[%s]\n' "$(conn dev-sqlite roastery "$D/roastery.db")" > "$D/connections.json"
  printf '%s' '{"connections":{"dev-sqlite":{"enabled":true}}}' > "$D/mask_settings.json"
  run tab-mask "$D" tab/mask.test.tsx
  run tab-grid-copy "$D" tab/grid-copy.test.tsx
  D="$ROOT/tab-advisor"; mkdir -p "$D"
  sqlite3 "$D/roastery.db" < "$HERE/roastery-seed.sql"
  printf '[%s]\n' "$(conn dev-sqlite roastery "$D/roastery.db")" > "$D/connections.json"
  IDX="select group_concat(name) from (select name from sqlite_master where type = 'index' order by name)"
  BEFORE=$(sqlite3 "$D/roastery.db" "$IDX")
  run tab-advisor "$D" tab/advisor.test.tsx
  [ "$(sqlite3 "$D/roastery.db" "$IDX")" = "$BEFORE" ] || { echo "advisor: 验证后库里多了索引"; FAILED=1; }
  # 写操作记录:先执行 / 撤销,再用新进程在同一配置目录里验证跨重启撤销
  D="$ROOT/tab-journal"; mkdir -p "$D"
  sqlite3 "$D/roastery.db" < "$HERE/roastery-seed.sql"
  printf '[%s]\n' "$(conn dev-sqlite roastery "$D/roastery.db")" > "$D/connections.json"
  run tab-journal "$D" tab/journal.test.tsx
  run tab-journal-restart "$D" tab/journal-restart.test.tsx
  [ "$(stat -f %Lp "$D/journal/dev-sqlite.jsonl" 2>/dev/null || stat -c %a "$D/journal/dev-sqlite.jsonl")" = 600 ] \
    || { echo "journal: 写日志文件应为 0600"; FAILED=1; }
  [ "$(sqlite3 "$D/roastery.db" "select count(*) from products where origin in ('Journal test', 'Restart test')")" = 0 ] \
    || { echo "journal: 撤销后数据应回到原样"; FAILED=1; }
  # 自然语言筛选:本地起一个 OpenAI 兼容的假服务,固定回一段筛选 JSON
  D="$ROOT/tab-nl"; mkdir -p "$D"
  sqlite3 "$D/roastery.db" < "$HERE/roastery-seed.sql"
  printf '[%s]\n' "$(conn dev-sqlite roastery "$D/roastery.db")" > "$D/connections.json"
  printf '%s' '{"conj":"and","filters":[{"col":"Origin","op":"eq","value":"Kenya"},{"col":"roast_level","op":"eq","value":"medium"},{"col":"rating","op":"gt","value":"4"}],"note":"rating 列不存在"}' > "$D/reply.txt"
  python3 "$HERE/ai-mock.py" "$D/reply.txt" "$D/requests.log" "$D/port" & MOCK=$!
  for _ in 1 2 3 4 5 6 7 8 9 10; do [ -s "$D/port" ] && break; sleep 0.2; done
  printf '{"providers":[{"id":"mock","name":"Mock","protocol":"openai","baseUrl":"http://127.0.0.1:%s","apiKey":"sk-test","enabled":true,"models":[{"id":"mock-model","enabled":true}]}],"current":{"providerId":"mock","model":"mock-model"}}' "$(cat "$D/port")" > "$D/ai_settings.json"
  run tab-nl "$D" tab/nl.test.tsx
  grep -q 'Request: Kenya medium' "$D/requests.log" || { echo "nl filter: 请求里没有用户原话"; FAILED=1; }
  grep -q 'Coffee 1' "$D/requests.log" || { echo "nl filter: 本地连接应附带样例行"; FAILED=1; }
  # 同一个库标成 prod:默认不允许 AI 读生产库数据,请求里不能有样例行
  printf '[%s]\n' "$(conn dev-sqlite roastery "$D/roastery.db" | sed 's/"env":"local"/"env":"prod"/')" > "$D/connections.json"
  : > "$D/requests.log"
  run tab-nl-prod "$D" tab/nl.test.tsx
  grep -q 'Request: Kenya medium' "$D/requests.log" || { echo "nl filter(prod): 请求里没有用户原话"; FAILED=1; }
  if grep -q 'Coffee 1' "$D/requests.log"; then echo "nl filter(prod): 不应附带样例行"; FAILED=1; fi
  kill $MOCK 2>/dev/null; wait $MOCK 2>/dev/null || true
fi

if want erd; then
  D="$ROOT/erd"; mkdir -p "$D"
  sqlite3 "$D/erd.db" "$ERD_SCHEMA"
  printf '[%s]\n' "$(conn c-erd erd "$D/erd.db")" > "$D/connections.json"
  run erd "$D" erd/erd.test.tsx
  run erd-unit "$D" erd/unit.test.ts
fi

if want dialogs; then
  D="$ROOT/dialogs"; mkdir -p "$D"
  sqlite3 "$D/test.db" "create table t(id integer primary key, name text); insert into t(name) values('a'),('b');"
  run dialogs "$D" dialogs/dialogs.test.tsx
  # 改连接配置:假的 PG / Redis 连接(原生的连接与查询用替身)。c-tunnel 标成 local 只为不碰系统钥匙串
  D="$ROOT/conn-edit"; mkdir -p "$D"
  net() { # id name kind env port database [ssh]
    printf '{"id":"%s","name":"%s","kind":"%s","env":"%s","host":"127.0.0.1","port":%s,"user":"","database":"%s","plaintextPassword":"","sslMode":"disable"%s}' "$1" "$2" "$3" "$4" "$5" "$6" "${7:-}"
  }
  printf '[%s,%s,%s,%s]\n' "$(net c-a a pg local 1 d)" \
    "$(net c-tunnel tunnel pg local 1 app ',"ssh":{"host":"bastion.example","port":22,"user":"ops","auth":"agent","keyPath":"","secret":"","proxyJump":""}')" \
    "$(net r-local redis-local redis local 1 0)" "$(net r-prod redis-prod redis prod 2 0)" > "$D/connections.json"
  printf '{"providers":[{"id":"mock","name":"Mock","protocol":"openai","baseUrl":"http://127.0.0.1:9","apiKey":"sk-test","enabled":true,"models":[{"id":"mock-model","enabled":true}]}],"current":{"providerId":"mock","model":"mock-model"}}' > "$D/ai_settings.json"
  run conn-edit "$D" dialogs/conn-edit.test.tsx
fi

# 真实窗口:只在显式要求时跑(会开窗口,需要桌面环境)
if [ "$ONLY" = native ]; then
  D="$ROOT/native-tab"; mkdir -p "$D"
  sqlite3 "$D/roastery.db" < "$HERE/roastery-seed.sql"
  printf '[%s]\n' "$(conn dev-sqlite roastery "$D/roastery.db")" > "$D/connections.json"
  echo "==> native-tab"
  DATUM_CONFIG_DIR="$D" nsh test --target "$(uname | tr A-Z a-z | sed 's/darwin/macos/')" tab/typing.native.test.tsx || FAILED=1
  D="$ROOT/native-chat"; mkdir -p "$D"
  echo "==> native-chat"
  DATUM_CONFIG_DIR="$D" nsh test --target "$(uname | tr A-Z a-z | sed 's/darwin/macos/')" chat/typing.native.test.tsx || FAILED=1
  D="$ROOT/native-workspace"; mkdir -p "$D"
  sqlite3 "$D/roastery.db" "create table products(id integer primary key, name text);"
  printf '[%s]\n' "$(conn c-roastery roastery "$D/roastery.db")" > "$D/connections.json"
  echo "==> native-workspace"
  DATUM_CONFIG_DIR="$D" nsh test --target "$(uname | tr A-Z a-z | sed 's/darwin/macos/')" workspace/workspace.native.test.tsx || FAILED=1
  D="$ROOT/native-erd"; mkdir -p "$D/saved"
  sqlite3 "$D/erd.db" "$ERD_SCHEMA"
  printf '[%s]\n' "$(conn c-erd erd "$D/erd.db")" > "$D/connections.json"
  echo "==> native-erd"
  DATUM_CONFIG_DIR="$D" DATUM_TEST_SAVE_DIR="$D/saved" nsh test --target "$(uname | tr A-Z a-z | sed 's/darwin/macos/')" erd/erd.native.test.tsx || FAILED=1
  # 导出的文件确实是 PNG
  png=$(ls "$D"/saved/erd_*.png 2>/dev/null | head -1)
  if [ -z "$png" ] || ! file "$png" | grep -q "PNG image data"; then echo "✗ 没有导出 PNG 文件:$(ls "$D/saved")"; FAILED=1; else echo "✓ $(file -b "$png")"; fi
fi

# 真实 MySQL 上的诊断操作与改表结构评估:需要本机 MySQL(root 无密码),设 DATUM_TEST_MYSQL=端口 才跑
if [ -n "${DATUM_TEST_MYSQL:-}" ] && want mysql; then
  D="$ROOT/mysql"; mkdir -p "$D"
  M="mysql -h127.0.0.1 -P$DATUM_TEST_MYSQL -uroot"
  # 上一次留下的 SLEEP 会话结束时会记进慢 SQL 排行:先结束掉
  kill_sleepers() {
    $M -N -e "SELECT CONCAT('KILL ', id, ';') FROM information_schema.processlist WHERE info LIKE '%datum_sleeper%' AND info NOT LIKE '%processlist%'" | $M >/dev/null 2>&1 || true
  }
  kill_sleepers
  $M -e "SET SESSION cte_max_recursion_depth = 5000; DROP DATABASE IF EXISTS datum_ui_test; CREATE DATABASE datum_ui_test; USE datum_ui_test;
    CREATE TABLE products (id INT PRIMARY KEY, name VARCHAR(40), price INT, INDEX idx_unused_name (name));
    INSERT INTO products VALUES (1,'a',1),(2,'b',2),(3,'c',3);
    CREATE TABLE big (id INT PRIMARY KEY, v INT);
    INSERT INTO big WITH RECURSIVE s(n) AS (SELECT 1 UNION ALL SELECT n + 1 FROM s WHERE n < 3000) SELECT n, n % 997 FROM s;
    TRUNCATE performance_schema.events_statements_summary_by_digest;
    SELECT COUNT(*) FROM big a JOIN big b ON a.v < b.v WHERE a.id > 10;" >/dev/null
  # 一个占着的会话:诊断「会话」里能看到它的 SQL
  $M -e "SELECT SLEEP(40) AS datum_sleeper" >/dev/null 2>&1 & SLEEPER=$!
  printf '[{"id":"my","name":"mysql","kind":"mysql","env":"local","host":"127.0.0.1","port":%s,"user":"root","database":"datum_ui_test","plaintextPassword":"","sslMode":"disable"}]\n' "$DATUM_TEST_MYSQL" > "$D/connections.json"
  run mysql "$D" tab/diag-mysql.test.tsx
  # 改表结构风险评估:表在诊断测试之后再建,不打乱诊断里按大小排的表清单
  $M datum_ui_test -e "CREATE TABLE alter_demo (id INT PRIMARY KEY, v INT, note VARCHAR(20)); INSERT INTO alter_demo VALUES (1, 1, 'a'), (2, 2, 'b');" >/dev/null
  run mysql-alter "$D" tab/alter-mysql.test.tsx
  # 字符集体检:utf8mb3 的表,外键两侧字符集不同(只能先建一致的外键,再关掉 foreign_key_checks 改一侧)
  $M datum_ui_test -e "CREATE TABLE members (id INT PRIMARY KEY, user_name VARCHAR(40) NOT NULL, UNIQUE KEY uk_user_name (user_name)) CHARACTER SET utf8mb4;
    CREATE TABLE legacy_users (id INT PRIMARY KEY, user_name VARCHAR(40) CHARACTER SET utf8mb4 NOT NULL, name VARCHAR(40),
      CONSTRAINT fk_legacy_member FOREIGN KEY (user_name) REFERENCES members (user_name)) CHARACTER SET utf8mb3;
    SET foreign_key_checks = 0;
    ALTER TABLE legacy_users MODIFY user_name VARCHAR(40) CHARACTER SET utf8mb3 NOT NULL;" >/dev/null
  run mysql-charset "$D" tab/charset-mysql.test.tsx
  run mysql-stop "$D" tab/stop.test.tsx
  kill $SLEEPER 2>/dev/null; wait $SLEEPER 2>/dev/null || true
  kill_sleepers
  $M -e "DROP DATABASE IF EXISTS datum_ui_test" >/dev/null
fi

# 真实 PostgreSQL 上的诊断操作:需要开了 pg_stat_statements 的 PG(postgres 用户免密),设 DATUM_TEST_PG=端口 才跑;
# 本机没有 psql 时用 DATUM_TEST_PSQL 指定,如 "docker exec -i 容器名 psql -U postgres"
if [ -n "${DATUM_TEST_PG:-}" ] && want pg; then
  D="$ROOT/pg"; mkdir -p "$D"
  P="${DATUM_TEST_PSQL:-psql -h 127.0.0.1 -p $DATUM_TEST_PG -U postgres} -v ON_ERROR_STOP=1 -q"
  $P -d postgres -c "DROP DATABASE IF EXISTS datum_ui_test" -c "CREATE DATABASE datum_ui_test" >/dev/null
  $P -d datum_ui_test >/dev/null <<'SQL'
CREATE EXTENSION IF NOT EXISTS pg_stat_statements;
CREATE TABLE products (id int PRIMARY KEY, name text, price int);
CREATE INDEX idx_unused_name ON products (name);
CREATE TABLE big AS SELECT g AS id, g % 997 AS v FROM generate_series(1, 3000) g;
-- JSONB:250 行,第 n 行 customer.zipcode = 10000 + n,只有前 3 行 tier 是 gold
CREATE TABLE events (id int PRIMARY KEY, payload jsonb, note text);
INSERT INTO events SELECT g, jsonb_build_object(
    'kind', CASE WHEN g % 2 = 0 THEN 'click' ELSE 'view' END,
    'amount', g * 10,
    'flags', jsonb_build_array(g % 3 = 0),
    'customer', jsonb_build_object('tier', CASE WHEN g <= 3 THEN 'gold' ELSE 'basic' END, 'zipcode', 10000 + g)),
  'n' || g FROM generate_series(1, 250) g;
SELECT pg_stat_statements_reset();
SELECT count(*) FROM big a JOIN big b ON a.v < b.v WHERE a.id > 10;
SQL
  printf '[{"id":"pg","name":"pg","kind":"pg","env":"local","host":"127.0.0.1","port":%s,"user":"postgres","database":"datum_ui_test","plaintextPassword":"","sslMode":"disable"}]\n' "$DATUM_TEST_PG" > "$D/connections.json"
  run pg "$D" tab/diag-pg.test.tsx
  run pg-jsonb "$D" tab/jsonb-pg.test.tsx
  run pg-stop "$D" tab/stop.test.tsx
  $P -d postgres -c "DROP DATABASE IF EXISTS datum_ui_test WITH (FORCE)" >/dev/null
fi

# 经 SSH 跳板的首次连接(主机指纹确认):DATUM_TEST_SSH=主机:端口:用户、DATUM_TEST_SSH_KEY=私钥路径、
# DATUM_TEST_SSH_REDIS=跳板机视角下 127.0.0.1 上的 Redis 端口(会写一个 key;本机要有 redis-cli 能经 ssh 写入,
# 或事先在跳板机上 SET datum:ssh-ok 1)
if [ -n "${DATUM_TEST_SSH:-}" ] && want ssh; then
  D="$ROOT/ssh"; mkdir -p "$D"
  SSH_HOST=${DATUM_TEST_SSH%%:*}; REST=${DATUM_TEST_SSH#*:}; SSH_PORT=${REST%%:*}; SSH_USER=${REST#*:}
  ssh -i "$DATUM_TEST_SSH_KEY" -o StrictHostKeyChecking=no -o UserKnownHostsFile=/dev/null -o BatchMode=yes -p "$SSH_PORT" "$SSH_USER@$SSH_HOST" \
    "redis-cli -p $DATUM_TEST_SSH_REDIS SET datum:ssh-ok 1" >/dev/null 2>&1 || true
  printf '[{"id":"ssh-redis","name":"ssh-redis","kind":"redis","env":"local","host":"127.0.0.1","port":%s,"user":"","database":"0","plaintextPassword":"","sslMode":"disable","ssh":{"host":"%s","port":%s,"user":"%s","auth":"key","keyPath":"%s"}}]\n' \
    "$DATUM_TEST_SSH_REDIS" "$SSH_HOST" "$SSH_PORT" "$SSH_USER" "$DATUM_TEST_SSH_KEY" > "$D/connections.json"
  run ssh "$D" workspace/ssh-trust.test.tsx
fi

# Redis 分析(多级前缀、删除大 key、集群逐节点扫描)、实时(Pub/Sub、MONITOR)与 Lua 脚本:DATUM_TEST_REDIS=单机端口(会清空库 0,只用测试实例;
# Lua 脚本用库 11,其中有只读死循环脚本,结束时会 SCRIPT KILL 掉);
# DATUM_TEST_REDIS_CLUSTER=三主节点集群的首个端口(各节点端口依次 +1,宣告地址 127.0.0.1)
if { [ -n "${DATUM_TEST_REDIS:-}" ] || [ -n "${DATUM_TEST_REDIS_CLUSTER:-}" ]; } && want redis; then
  D="$ROOT/redis"; mkdir -p "$D"
  rconn() { printf '{"id":"%s","name":"%s","kind":"redis","env":"local","host":"127.0.0.1","port":%s,"user":"","database":"%s","plaintextPassword":"","sslMode":"disable"}' "$1" "$2" "$3" "${4:-0}"; }
  LIST=""
  [ -n "${DATUM_TEST_REDIS:-}" ] && LIST="$(rconn rs redis-single "$DATUM_TEST_REDIS")"
  if [ -n "${DATUM_TEST_REDIS_CLUSTER:-}" ]; then
    C=$DATUM_TEST_REDIS_CLUSTER
    for i in 0 1 2; do LIST="${LIST:+$LIST,}$(rconn "rc$i" "cluster-$i" $((C + i)))"; done
  fi
  printf '[%s]\n' "$LIST" > "$D/connections.json"
  run redis "$D" tab/redis-insight.test.tsx
  run redis-live "$D" tab/redis-live.test.tsx
  if [ -n "${DATUM_TEST_REDIS:-}" ]; then
    D="$ROOT/redis-lua"; mkdir -p "$D"
    printf '[%s]\n' "$(rconn rl redis-lua "$DATUM_TEST_REDIS" 11)" > "$D/connections.json"
    run redis-lua "$D" tab/redis-lua.test.tsx
  fi
fi

if want chat; then
  D="$ROOT/chat"; mkdir -p "$D"
  run chat "$D" chat/chat.test.tsx
fi

if [ -n "$COV" ]; then
  if ls .nsh/coverage/runs/*.info >/dev/null 2>&1; then
    cat .nsh/coverage/runs/*.info > .nsh/coverage/all.info
    echo "==> coverage: $APP/.nsh/coverage/all.info(各次运行在 .nsh/coverage/runs/)"
  else
    echo "==> coverage: 没有生成报告"
  fi
fi

exit $FAILED
