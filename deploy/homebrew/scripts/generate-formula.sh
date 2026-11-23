#!/usr/bin/env bash
set -euo pipefail

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
HB_DIR="$(cd "$SCRIPT_DIR/.." && pwd)"

readonly VERSION="0.0.0-boot"
URL_ARM64="${URL_ARM64:-${URL:-}}"
SHA256_ARM64="${SHA256_ARM64:-${SHA256:-}}"
URL_AMD64="${URL_AMD64:-${URL:-}}"
SHA256_AMD64="${SHA256_AMD64:-${SHA256:-}}"

if [[ -z "$URL_ARM64" || -z "$URL_AMD64" ]]; then
  echo "错误: 缺少 URL（tarball 的可下载地址）。可用以下任一方式："
  echo "  - 同时提供 URL_ARM64 / URL_AMD64"
  echo "  - 或提供 URL（将同时用于 arm64/amd64，不推荐）"
  exit 1
fi
if [[ -z "$SHA256_ARM64" || -z "$SHA256_AMD64" ]]; then
  echo "错误: 缺少 SHA256（tarball 的 sha256）。可用以下任一方式："
  echo "  - 同时提供 SHA256_ARM64 / SHA256_AMD64"
  echo "  - 或提供 SHA256（将同时用于 arm64/amd64，不推荐）"
  exit 1
fi

tmpl="${HB_DIR}/Formula/ng-gateway.rb.tmpl"
out="${HB_DIR}/Formula/ng-gateway.rb"

if [[ ! -f "$tmpl" ]]; then
  echo "错误: 未找到模板: ${tmpl}"
  exit 1
fi

export VERSION URL_ARM64 SHA256_ARM64 URL_AMD64 SHA256_AMD64
ruby - "$tmpl" "$out" <<'RUBY'
# encoding: UTF-8
require "tempfile"

template_path, output = ARGV
%w[SHA256_ARM64 SHA256_AMD64].each do |key|
  unless /\A[0-9a-f]{64}\z/i.match?(ENV.fetch(key))
    abort "错误: #{key} 需要 64 位十六进制 SHA256"
  end
end

source = File.read(template_path, encoding: "UTF-8")
fields = %w[VERSION URL_ARM64 SHA256_ARM64 URL_AMD64 SHA256_AMD64].to_h do |key|
  [%("{{#{key}}}"), ENV.fetch(key).dump]
end
pattern = Regexp.union(fields.keys)
unless source.scan(pattern).sort == fields.keys.sort
  abort "错误: Formula 模板缺少或重复了发布字段"
end
rendered = source.gsub(pattern, fields)

Tempfile.create([".ng-gateway-formula-", ".rb"], File.dirname(output)) do |file|
  file.binmode
  file.write(rendered)
  file.flush
  file.chmod(0o666 & ~File.umask)
  File.rename(file.path, output)
end
RUBY
echo "[ok] generated: ${out}"

