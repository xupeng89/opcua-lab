#!/usr/bin/env bash
# 生成实验用 CA 与 CA 签发的 OPC UA 证书（仅本地测试，不要用于生产）。
#
# 用法：
#   ./scripts/gen-dev-certs.sh
#       重建 CA，签发 client + 默认的两张服务端证书（server / server_secondary）。
#   ./scripts/gen-dev-certs.sh --keep-ca
#       保留现有 CA，只重签默认证书；CTT / UaExpert 里已建立的信任不会失效。
#   ./scripts/gen-dev-certs.sh --keep-ca <name> <san> [<name> <san> ...]
#       保留现有 CA，只重签指定名字的证书，name 决定文件名、私钥名与 Subject CN，san 即 subjectAltName。
#       只签部分证书必须配合 --keep-ca；重建 CA 会清空信任目录，此时应不带位置参数整套重签。
#       例：./scripts/gen-dev-certs.sh --keep-ca server_secondary "IP:172.17.2.162,URI:urn:dtsp:opcua:server:secondary"
#
# 一个服务端实例一张证书、一份私钥：8840 用 server，8841 用 server_secondary。
# 证书名一律由参数传入，脚本里不写死具体文件。
set -euo pipefail
cd "$(dirname "$0")/.."

pki=config/pki

# 默认证书集：<证书名>|<subjectAltName>，可被命令行参数整体替换。
# 服务端证书不能出现 localhost / 127.0.0.1：CTT（UA .NET 校验器）会直接判为
# "Using a localhost as Hostname in a certificate or EndpointUrl is not allowed"；
# URI 段必须与对应连接的 application_uri 一致，否则协议栈加载证书时会校验失败。
default_servers=(
  "server|IP:172.17.2.162,URI:urn:dtsp:opcua:server:main"
  "server_secondary|IP:172.17.2.162,URI:urn:dtsp:opcua:server:secondary"
)
# 客户端证书（自家 client / TUI 用），保留回环地址方便本机调试。
client_san="DNS:localhost,IP:127.0.0.1,IP:172.17.2.162,URI:urn:dtsp:opcua:client"

keep_ca=false
if [ "${1:-}" = "--keep-ca" ]; then
  keep_ca=true
  shift
fi

# 先校验参数再动 PKI 目录：位置参数只重签指定证书，重建 CA 会清空信任目录，
# 两者组合会留下未重签的旧证书（client / 其他服务端）与新 CA 不匹配。
if [ $# -gt 0 ]; then
  if [ $(( $# % 2 )) -ne 0 ]; then
    echo "参数必须成对出现：<name> <san> [<name> <san> ...]" >&2
    exit 1
  fi
  if ! $keep_ca; then
    echo "位置参数只重签指定证书，必须与 --keep-ca 一起使用；要重建 CA 并整套重签请不带位置参数运行" >&2
    exit 1
  fi
fi

mkdir -p "$pki/ca" "$pki/trust-client" "$pki/trust-server"

ca_key="$pki/ca/ca.key"
ca_der="$pki/ca/ca.der"
ca_pem="$pki/ca/ca.pem"

if $keep_ca; then
  for file in "$ca_key" "$ca_pem"; do
    [ -f "$file" ] || { echo "缺少 $file，无法 --keep-ca；请去掉该参数重建 CA" >&2; exit 1; }
  done
  echo "keep existing CA: $ca_der"
else
  # 重建 CA 时清掉旧信任证书，保证信任目录里只有当前 CA。
  rm -f "$pki/trust-client"/* "$pki/trust-server"/* "$pki/ca"/*

  # 根 CA（RSA 2048：Basic256Sha256 / Aes256Sha256RsaPss 均为 RSA 策略）。
  openssl req -x509 -newkey rsa:2048 -nodes \
    -keyout "$ca_key" \
    -out "$ca_der" \
    -outform DER \
    -days 3650 \
    -subj "/C=CN/ST=Beijing/L=Beijing/O=DTSP-CA/CN=DTSP Dev Root CA" \
    -addext "basicConstraints=critical,CA:TRUE" \
    -addext "keyUsage=critical,keyCertSign,cRLSign" \
    -addext "subjectKeyIdentifier=hash" \
    -addext "authorityKeyIdentifier=keyid:always"
  # 系统自带 LibreSSL 的 x509 -req 只认 PEM 形式的 CA，这里额外留一份 PEM 供签发使用。
  openssl x509 -inform DER -in "$ca_der" -out "$ca_pem"
  echo "generated CA: $ca_der"
fi

# sign <证书名> <subjectAltName>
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
    -subj "/C=CN/ST=Beijing/L=Beijing/O=DTSP/CN=$name"

  cat > "$ext" <<EOF
subjectAltName = $san
basicConstraints = critical,CA:FALSE
keyUsage = critical,digitalSignature,nonRepudiation,keyEncipherment,dataEncipherment
extendedKeyUsage = serverAuth,clientAuth
subjectKeyIdentifier = hash
EOF

  # 先写临时文件再 mv：LibreSSL 中途报错时不会把目标证书截成 0 字节。
  openssl x509 -req \
    -in "$csr" \
    -CA "$ca_pem" -CAkey "$ca_key" -CAcreateserial -CAserial "$pki/ca/ca.srl" \
    -out "$der.new" \
    -outform DER \
    -days 3650 \
    -sha256 \
    -extfile "$ext"

  mv "$der.new" "$der"
  rm -f "$csr" "$ext"
  echo "generated $der"
}

# 带位置参数时（前面已强制要求 --keep-ca）只签指定证书；否则走默认集合，并顺带重签客户端证书。
if [ $# -gt 0 ]; then
  targets=()
  while [ $# -gt 0 ]; do
    targets+=("$1|$2")
    shift 2
  done
else
  targets=("${default_servers[@]}")
  sign client "$client_san"
fi

for target in "${targets[@]}"; do
  sign "${target%%|*}" "${target#*|}"
done

if ! $keep_ca; then
  # 客户端用根 CA 做链校验；async-opcua 服务端按客户端叶子证书规范指纹匹配，
  # 因此 trust-server 必须同时放入客户端叶子证书（根 CA 仅作为辅助保留）。
  cp "$ca_der" "$pki/trust-client/"
  cp "$ca_der" "$pki/trust-server/"
  cp "$pki/client.der" "$pki/trust-server/"
  echo "done: trust-client 含根 CA；trust-server 含根 CA + 客户端叶子证书（服务端按叶子指纹匹配）"
else
  echo "done: CA kept, trust list untouched"
fi