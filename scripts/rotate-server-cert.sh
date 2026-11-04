#!/usr/bin/env bash
# 轮换服务端叶子证书，保留根 CA 与客户端信任列表。
# 用法：./scripts/rotate-server-cert.sh [PKI_DIR]（缺省 config/pki）
set -euo pipefail
cd "$(dirname "$0")/.."

pki=${1:-config/pki}
ca_key="$pki/ca/ca.key"
ca_der="$pki/ca/ca.der"
server_key="$pki/server.key"
server_der="$pki/server.der"

if [[ ! -f "$ca_key" || ! -f "$ca_der" ]]; then
  echo "缺少根 CA：$ca_der 或 $ca_key" >&2
  echo "请先执行 ./scripts/gen-dev-certs.sh" >&2
  exit 1
fi

if [[ ! -f "$server_key" || ! -f "$server_der" ]]; then
  echo "缺少现有服务端证书，无法备份：$server_der 或 $server_key" >&2
  exit 1
fi

stamp=$(date +%Y%m%d-%H%M%S)
backup_key="$server_key.bak.$stamp"
backup_der="$server_der.bak.$stamp"
cp "$server_key" "$backup_key"
cp "$server_der" "$backup_der"

key_tmp=$(mktemp "$pki/server.key.XXXXXX")
csr=$(mktemp "$pki/server.csr.XXXXXX")
ext=$(mktemp "$pki/server.ext.XXXXXX")
der_tmp=$(mktemp "$pki/server.der.XXXXXX")
trap 'rm -f "$key_tmp" "$csr" "$ext" "$der_tmp"' EXIT

openssl req -new -newkey rsa:2048 -nodes \
  -keyout "$key_tmp" \
  -out "$csr" \
  -subj "/C=CN/O=DTSP/CN=server"

cat > "$ext" <<'EOF'
subjectAltName = DNS:localhost,IP:127.0.0.1,URI:urn:open62541.unconfigured.application,URI:urn:dtsp:opcua:server
basicConstraints = critical,CA:FALSE
keyUsage = critical,digitalSignature,nonRepudiation,keyEncipherment,dataEncipherment
extendedKeyUsage = serverAuth,clientAuth
EOF

serial_args=(-CAcreateserial)
for candidate in "$pki/ca"/*.srl; do
  if [[ -f "$candidate" ]]; then
    serial_args=(-CAserial "$candidate")
    break
  fi
done

openssl x509 -req \
  -in "$csr" \
  -CA "$ca_der" -CAkey "$ca_key" "${serial_args[@]}" \
  -out "$der_tmp" \
  -outform DER \
  -days 3650 \
  -sha256 \
  -extfile "$ext"

# 签发后确认证书与私钥匹配，避免把不匹配的一对写回配置。
cert_pub=$(openssl x509 -inform DER -in "$der_tmp" -noout -pubkey)
key_pub=$(openssl pkey -in "$key_tmp" -pubout)
if [[ "$cert_pub" != "$key_pub" ]]; then
  echo "新证书与私钥不匹配，未覆盖现有文件" >&2
  exit 1
fi

chmod 600 "$key_tmp"
mv "$key_tmp" "$server_key"
mv "$der_tmp" "$server_der"

echo "rotated: $server_der"
echo "backup:  $backup_der, $backup_key"
echo "根 CA 不变，客户端 trust_list 无需更新。"
echo "Server 会在约 1 秒内自动重建 UA_Server 加载新证书；客户端会自动重连。"
