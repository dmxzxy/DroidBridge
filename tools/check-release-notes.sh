#!/bin/sh
# 校验 docs/releases/vX.Y.Z.md 是否符合 docs/RELEASING.md 的发布说明格式：
#   sh tools/check-release-notes.sh <文件路径> [期望标签，默认从文件名取]
#
# 规则：
#   1. 文件名形如 v0.12.2.md（或显式传入期望标签）
#   2. 第一行：<tag>: <英文概要>
#   3. 至少一个双语分类标题：<English> / <中文>
#   4. 每条 "- <英文>" 的下一行必须有两空格缩进的中文说明
#   5. 最后一个非空行：**Full Changelog**: https://github.com/.../compare/v...<tag>
set -eu

FILE=${1:?usage: check-release-notes.sh <file> [tag]}
TAG=${2:-$(basename "$FILE" .md)}

if [ ! -f "$FILE" ]; then
  echo "ERROR: release notes file not found: $FILE" >&2
  exit 1
fi

case "$TAG" in
  v[0-9]*.[0-9]*.[0-9]*) ;;
  *)
    echo "ERROR: tag must look like vX.Y.Z, got: $TAG" >&2
    exit 1
    ;;
esac

# 去掉 CRLF 后统一用 awk 检查，兼容 Linux / macOS / Git Bash
tr -d '\r' < "$FILE" | CHECK_FILE="$FILE" CHECK_TAG="$TAG" awk '
BEGIN {
  file = ENVIRON["CHECK_FILE"]
  tag = ENVIRON["CHECK_TAG"]
}
function err(msg) {
  printf "ERROR (%s): %s\n", file, msg > "/dev/stderr"
  fail = 1
}
{
  lines[NR] = $0
  if ($0 ~ /[^ \t]/) last_nonempty = NR
}
END {
  if (NR == 0 || last_nonempty == 0) {
    err("file is empty")
    exit 1
  }

  # 1. 第一行：<tag>: <非空英文概要>
  prefix = tag ": "
  if (index(lines[1], prefix) != 1 || length(lines[1]) <= length(prefix)) {
    err("line 1 must start with \"" prefix "\" followed by a summary, got: " lines[1])
  }

  # 2. 分类标题与双语列表项
  sections = 0
  bullets = 0
  for (i = 2; i <= last_nonempty; i++) {
    l = lines[i]
    if (l ~ /^[A-Za-z][A-Za-z0-9 &\/-]* \/ [^ ]/) {
      sections++
    }
    if (l ~ /^- /) {
      bullets++
      if (i >= last_nonempty) {
        err("line " i ": bullet is missing its 2-space-indented Chinese line")
      } else {
        nxt = lines[i + 1]
        if (nxt !~ /^  [^ ]/) {
          err("line " (i + 1) ": expected 2-space-indented Chinese line after bullet on line " i)
        } else if (nxt ~ /^[ -~]+$/) {
          err("line " (i + 1) ": translation line after bullet on line " i " contains only ASCII (missing Chinese?)")
        }
      }
    }
  }
  if (sections == 0) {
    err("no bilingual section header found (expected e.g. \"Fixes / 修复\")")
  }
  if (bullets == 0) {
    err("no bullet items found (expected lines starting with \"- \")")
  }

  # 3. 最后一行：Full Changelog 链接，且结尾为 ...<tag>
  last = lines[last_nonempty]
  tail = "..." tag
  if (last !~ /^\*\*Full Changelog\*\*: https:\/\/github\.com\/[^\/]+\/[^\/]+\/compare\/v[0-9]+\.[0-9]+\.[0-9]+/ || substr(last, length(last) - length(tail) + 1) != tail) {
    err("last line must be \"**Full Changelog**: https://github.com/<owner>/<repo>/compare/v<prev>" tail "\", got: " last)
  }

  if (fail) exit 1
  printf "ok: %s matches release notes format (%d sections, %d items)\n", file, sections, bullets
}
'
