#!/usr/bin/env bash
# 生成实验用自签名证书（仅本地测试，不要用于生产）。
# 用法：./scripts/gen-dev-certs.sh
set -euo pipefail
cd "$(dirname "$0")/.."

pki=config/pki
mkdir -p "$pki/trust-client" "$pki/trust-server"

generate() {
  local name=$1
  local san=$2
  openssl req -x509 -newkey rsa:2048 -nodes \
    -keyout "$pki/$name.key" \
    -out "$pki/$name.der" \
    -outform DER \
    -days 3650 \
    -subj "/C=CN/O=DTSP/CN=localhost" \
    -addext "subjectAltName=$san"
  echo "generated $pki/$name.der"
}

# 服务端默认 Application URI 由 open62541 固定；带上网关配置里的应用 URI 以便监控客户端复用。
generate server "DNS:localhost,IP:127.0.0.1,URI:urn:open62541.unconfigured.application,URI:urn:dtsp:opcua:server"
generate client "DNS:localhost,IP:127.0.0.1,URI:urn:dtsp:opcua:client"

cp "$pki/server.der" "$pki/trust-client/"
cp "$pki/client.der" "$pki/trust-server/"
echo "done: trust lists ready"
