#!/usr/bin/env bash
# 在 macOS 登录钥匙串中创建并信任一张固定的本地代码签名证书，避免 ad-hoc 签名在每次重编后
# 变更二进制哈希导致 macOS 钥匙串（login keychain）ACL 失效并反复弹窗授权。
#
# 用法：
#   bash scripts/setup_macos_codesign_cert.sh                                # 默认创建 "XiaomiInterconnect Local Dev"
#   bash scripts/setup_macos_codesign_cert.sh "My Custom Codesign Cert"      # 自定义证书名称
set -euo pipefail

if [[ "$(uname -s)" != "Darwin" ]]; then
    echo "错误：此脚本仅支持在 macOS 上运行" >&2
    exit 1
fi

CERT_NAME="${1:-${CODESIGN_IDENTITY:-XiaomiInterconnect Local Dev}}"
KEYCHAIN_PATH="${HOME}/Library/Keychains/login.keychain-db"
OPENSSL_BIN="/usr/bin/openssl"

if [[ ! -x "$OPENSSL_BIN" ]]; then
    OPENSSL_BIN="$(command -v openssl || true)"
fi
[[ -n "$OPENSSL_BIN" ]] || { echo "错误：未找到 openssl" >&2; exit 1; }
command -v security >/dev/null 2>&1 || { echo "错误：未找到 macOS security 命令" >&2; exit 1; }

# 幂等检查：若同名有效代码签名身份已存在，直接返回就绪状态。
if security find-identity -v -p codesigning "$KEYCHAIN_PATH" 2>/dev/null | grep -Fq "\"${CERT_NAME}\""; then
    echo "已存在有效的本地代码签名证书：${CERT_NAME}"
    echo "可直接运行 scripts/package_release_macos.sh（将自动探测并使用该证书）。"
    exit 0
fi

TMP_DIR="$(mktemp -d)"
cleanup() {
    rm -rf "$TMP_DIR"
}
trap cleanup EXIT

CONF_FILE="$TMP_DIR/openssl.cnf"
KEY_FILE="$TMP_DIR/codesign.key"
CERT_FILE="$TMP_DIR/codesign.crt"
P12_FILE="$TMP_DIR/codesign.p12"
# 临时导出密码仅用于导入当前钥匙串，随临时目录一同销毁。
P12_PASS="$("$OPENSSL_BIN" rand -hex 16)"

cat > "$CONF_FILE" <<EOF
[req]
distinguished_name = req_dn
x509_extensions = codesign_ext
prompt = no

[req_dn]
CN = ${CERT_NAME}

[codesign_ext]
basicConstraints = critical, CA:false
keyUsage = critical, digitalSignature
extendedKeyUsage = critical, codeSigning
subjectKeyIdentifier = hash
EOF

echo "正在生成本地代码签名证书（CN=${CERT_NAME}，RSA 2048，有效期 10 年）..."
"$OPENSSL_BIN" req \
    -x509 \
    -newkey rsa:2048 \
    -nodes \
    -sha256 \
    -days 3650 \
    -config "$CONF_FILE" \
    -extensions codesign_ext \
    -keyout "$KEY_FILE" \
    -out "$CERT_FILE" >/dev/null 2>&1

"$OPENSSL_BIN" pkcs12 \
    -export \
    -inkey "$KEY_FILE" \
    -in "$CERT_FILE" \
    -out "$P12_FILE" \
    -passout "pass:${P12_PASS}" >/dev/null 2>&1

echo "正在将证书与私钥导入登录钥匙串（${KEYCHAIN_PATH}）..."
security import "$P12_FILE" \
    -k "$KEYCHAIN_PATH" \
    -P "$P12_PASS" \
    -T /usr/bin/codesign \
    -T /usr/bin/security >/dev/null

echo "正在配置代码签名信任策略（系统会弹出一次授权窗口以确认信任该本地证书）..."
security add-trusted-cert -p codeSign -k "$KEYCHAIN_PATH" "$CERT_FILE"

if security find-identity -v -p codesigning "$KEYCHAIN_PATH" 2>/dev/null | grep -Fq "\"${CERT_NAME}\""; then
    echo "已完成！有效代码签名证书已就绪：${CERT_NAME}"
    echo "后续运行 scripts/package_release_macos.sh 将自动使用该证书签名。"
else
    echo "警告：证书已导入，但尚未被识别为有效代码签名身份。" >&2
    echo "请打开「钥匙串访问」->「登录」->「我的证书」，双击「${CERT_NAME}」，将「信任 -> 代码签名」设为「始终信任」。" >&2
    exit 1
fi
