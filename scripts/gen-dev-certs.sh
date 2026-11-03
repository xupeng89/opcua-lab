#!/usr/bin/env bash
# 生成实验用 CA 与 CA 签发的 OPC UA 证书（仅本地测试，不要用于生产）。
# 用法：./scripts/gen-dev-certs.sh
set -euo pipefail
cd "$(dirname "$0")/.."

pki=config/pki
mkdir -p "$pki/ca" "$pki/trust-client" "$pki/trust-server"
# 每次重新生成 CA，清掉旧的信任证书，保证信任目录里只有当前 CA。
rm -f "$pki/trust-client"/* "$pki/trust-server"/* "$pki/ca"/*.srl

ca_key="$pki/ca/ca.key"
ca_der="$pki/ca/ca.der"

# 根 CA（RSA 2048：Basic256Sha256 / Aes256Sha256RsaPss 均为 RSA 策略）。
openssl req -x509 -newkey rsa:2048 -nodes \
  -keyout "$ca_key" \
  -out "$ca_der" \
  -outform DER \
  -days 3650 \
  -subj "/C=CN/O=DTSP-CA/CN=DTSP Dev Root CA" \
  -addext "basicConstraints=critical,CA:TRUE" \
  -addext "keyUsage=critical,keyCertSign,cRLSign"
echo "generated CA: $ca_der"

sign() {
  local name=$1
  local san=$2
  local key="$pki/$name.key"
  local csr="$pki/$name.csr"
  local der="$pki/$name.der"
  local ext="$pki/$name.ext"

  openssl req -new -newkey rsa:2048 -nodes \
    -keyout "$key" \
    -out "$csr" \
    -subj "/C=CN/O=DTSP/CN=$name"

  cat > "$ext" <<EOF
subjectAltName = $san
basicConstraints = critical,CA:FALSE
keyUsage = critical,digitalSignature,nonRepudiation,keyEncipherment,dataEncipherment
extendedKeyUsage = serverAuth,clientAuth
EOF

  openssl x509 -req \
    -in "$csr" \
    -CA "$ca_der" -CAkey "$ca_key" -CAcreateserial \
    -out "$der" \
    -outform DER \
    -days 3650 \
    -sha256 \
    -extfile "$ext"

  rm -f "$csr" "$ext"
  echo "generated $der"
}

# 签发 server / client，SAN 保留 OPC UA Application URI。
sign server "DNS:localhost,IP:127.0.0.1,URI:urn:open62541.unconfigured.application,URI:urn:dtsp:opcua:server"
sign client "DNS:localhost,IP:127.0.0.1,URI:urn:dtsp:opcua:client"

# 客户端信任目录只放根 CA；服务端当前仍只能 accept_all，trust-server 暂不生效。
cp "$ca_der" "$pki/trust-client/"
cp "$ca_der" "$pki/trust-server/"

echo "done: trust list contains root CA only"
