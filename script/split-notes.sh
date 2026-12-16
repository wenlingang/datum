#!/usr/bin/env bash
# 把附注标签的发布说明按语言拆开,给 nsh update-manifest 的 --notes 用(应用内按界面语言显示)。
# 说明的写法:每种语言一段,段首是单独一行「Datum <版本>」,先英文、后中文。
# 用法:script/split-notes.sh <说明文件> <输出目录>  → <输出目录>/en.md、<输出目录>/zh.md
# 段数不是 2 时报错退出,不生成任何文件(宁可发版失败,也不发出半边说明)。
set -euo pipefail
in=${1:?用法: split-notes.sh <说明文件> <输出目录>}
out=${2:?用法: split-notes.sh <说明文件> <输出目录>}

count=$(grep -c '^Datum [0-9][^ ]*$' "$in" || true)
if [[ $count != 2 ]]; then
  echo "❌ 发布说明应有英文、中文两段(各以「Datum <版本>」开头),实际 $count 段:$in" >&2
  exit 1
fi

# 第 n 段:标题行之后到下一个标题行之前,去掉首尾空行
section() {
  awk -v want="$1" '
    /^Datum [0-9][^ ]*$/ { n++; next }
    n == want { lines[++k] = $0 }
    END {
      s = 1; while (s <= k && lines[s] ~ /^[[:space:]]*$/) s++
      e = k; while (e >= s && lines[e] ~ /^[[:space:]]*$/) e--
      for (i = s; i <= e; i++) print lines[i]
    }' "$in"
}

mkdir -p "$out"
section 1 > "$out/en.md"
section 2 > "$out/zh.md"
