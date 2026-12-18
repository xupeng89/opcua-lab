#!/usr/bin/env bash
# 轮换服务端叶子证书，保留根 CA、信任目录与旧证书备份。
#
# 用法：./scripts/rotate-server-cert.sh [PKI_DIR] [NAME] [SAN]
#   PKI_DIR 缺省 config/pki
#   NAME    缺省 server（8840 实例）；server_secondary 对应 8841 实例
#   SAN     缺省按 NAME 取与 gen-dev-certs.sh 一致的默认值；其他名字必须显式给
#   例：./scripts/rotate-server-cert.sh config/pki server_secondary
#
# 生成的证书与 gen-dev-certs.sh 保持同一套约束：
#   - Subject 带 ST/L（UA .NET 校验器要求 L 或 DC）；
#   - 服务端 SAN 不能带 localhost / 127.0.0.1（CTT 会直接拒绝）；
#   - URI 段必须等于连接配置里的 application_uri（open62541 加载证书时校验）。
set -euo pipefail
cd "$(dirname "$0")/.."

pki=${1:-config/pki}
name=${2:-server}

case "$name" in
  server) default_san="IP:172.17.2.162,URI:urn:dtsp:opcua:server:main" ;;
  server_secondary) default_san="IP:172.17.2.162,URI:urn:dtsp:opcua:server:secondary" ;;
  *) default_san="" ;;
esac
san=${3:-$default_san}
if [[ -z "$san" ]]; then
  echo "未知证书名 $name：请显式传 SAN，例如 $0 $pki $name \"IP:172.17.2.162,URI:urn:dtsp:opcua:server:main\"" >&2
  exit 1
fi

ca_key="$pki/ca/ca.key"
ca_der="$pki/ca/ca.der"
ca_pem="$pki/ca/ca.pem"
cert_key="$pki/$name.key"
cert_der="$pki/$name.der"

if [[ ! -f "$ca_key" || ! -f "$ca_der" ]]; then
  echo "缺少根 CA：$ca_der 或 $ca_key" >&2
  echo "请先执行 ./scripts/gen-dev-certs.sh" >&2
  exit 1
fi
if [[ ! -f "$cert_key" || ! -f "$cert_der" ]]; then
  echo "缺少现有服务端证书，无法备份：$cert_der 或 $cert_key" >&2
  exit 1
fi

tmp_files=()
cleanup() { rm -f "${tmp_files[@]}"; }
trap cleanup EXIT

# 系统自带 LibreSSL 的 x509 -req 只认 PEM 形式的 CA；ca.pem 不存在时从 ca.der 转一份。
if [[ -f "$ca_pem" ]]; then
  :
else
  ca_pem=$(mktemp "$pki/ca/.ca.pem.XXXXXX")
  tmp_files+=("$ca_pem")
  openssl x509 -inform DER -in "$ca_der" -out "$ca_pem"
fi

stamp=$(date +%Y%m%d-%H%M%S)
backup_key="$cert_key.bak.$stamp"
backup_der="$cert_der.bak.$stamp"
cp "$cert_key" "$backup_key"
cp "$cert_der" "$backup_der"

key_tmp=$(mktemp "$pki/$name.key.XXXXXX")
csr=$(mktemp "$pki/$name.csr.XXXXXX")
ext=$(mktemp "$pki/$name.ext.XXXXXX")
der_tmp=$(mktemp "$pki/$name.der.XXXXXX")
tmp_files+=("$key_tmp" "$csr" "$ext" "$der_tmp")

openssl req -new -newkey rsa:2048 -nodes \
  -keyout "$key_tmp" \
  -out "$csr" \
  -subj "/C=CN/ST=Beijing/L=Beijing/O=DTSP/CN=$name"

cat > "$ext" <<EOF
subjectAltName = $san
basicConstraints = critical,CA:FALSE
keyUsage = critical,digitalSignature,nonRepudiation,keyEncipherment,dataEncipherment
extendedKeyUsage = serverAuth,clientAuth
subjectKeyIdentifier = hash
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
  -CA "$ca_pem" -CAkey "$ca_key" "${serial_args[@]}" \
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
mv "$key_tmp" "$cert_key"
mv "$der_tmp" "$cert_der"

echo "rotated: $cert_der"
echo "backup:  $backup_der, $backup_key"
echo "SAN:     $san"
echo "根 CA 不变，客户端 trust_list 无需更新。"
echo "Server 会在约 1 秒内自动重建 UA_Server 加载新证书；客户端会自动重连。"