#!/usr/bin/env bash
set -euo pipefail

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
HB_DIR="$(cd "$SCRIPT_DIR/.." && pwd)"

REPO_ROOT="$(cd "$HB_DIR/../.." && pwd -P)"
release="$(cd "$REPO_ROOT" && cargo run --quiet --locked -p ng-gateway-xtask -- package version)"
selected="$(jq -er '.version' <<< "$release")"
if [[ "${VERSION:-$selected}" != "$selected" ]]; then
  echo "Expected the selected Gateway version $selected" >&2
  exit 1
fi
readonly VERSION="$selected"
: "${URL_ARM64:?Missing arm64 archive URL}" "${SHA256_ARM64:?Missing arm64 archive digest}"
: "${URL_AMD64:?Missing amd64 archive URL}" "${SHA256_AMD64:?Missing amd64 archive digest}"
for arch in arm64 amd64; do
  url="$URL_ARM64"
  [[ "$arch" == arm64 ]] || url="$URL_AMD64"
  path="${url%%\?*}"
  if [[ "${path##*/}" != "ng-gateway-$VERSION-darwin-$arch.tar.gz" ]]; then
    echo "Wrong Gateway version or architecture in $arch archive URL" >&2
    exit 1
  fi
done

tmpl="${HB_DIR}/Formula/ng-gateway.rb.tmpl"
out="${HB_DIR}/Formula/ng-gateway.rb"
if [[ $# -gt 0 ]]; then
  if [[ $# -ne 2 || "$1" != --output || -z "$2" ]]; then
    echo "用法: generate-formula.sh [--output PATH]" >&2
    exit 2
  fi
  out="$2"
fi

if [[ ! -f "$tmpl" ]]; then
  echo "错误: 未找到模板: ${tmpl}"
  exit 1
fi

export VERSION URL_ARM64 SHA256_ARM64 URL_AMD64 SHA256_AMD64
ruby - "$tmpl" "$out" "$SCRIPT_DIR/gateway_config.rb" <<'RUBY'
# encoding: UTF-8
require "tempfile"

template_path, output, renderer_path = ARGV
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
marker = "{{CONFIGURATION_RENDERER}}"
abort "错误: Formula 模板缺少或重复了配置渲染器" unless source.scan(marker).length == 1
renderer = File.read(renderer_path, encoding: "UTF-8")
rendered = source.gsub(pattern, fields).sub(marker) { renderer }

Tempfile.create([".ng-gateway-formula-", ".rb"], File.dirname(output)) do |file|
  file.binmode
  file.write(rendered)
  file.flush
  file.chmod(0o666 & ~File.umask)
  File.rename(file.path, output)
end
RUBY
echo "[ok] generated: ${out}"

