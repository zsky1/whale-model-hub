#!/usr/bin/env bash
# 在 macOS 本机一键构建可上传 Release 的安装包（.app / .dmg / .app.zip / .pkg）。
#
# 用法：
#   bash scripts/build_macos_release.sh
#
# 环境变量（可选）：
#   CARGO                   cargo 路径，默认自动探测（含 ~/.cargo/bin/cargo）
#   MACOS_SKIP_CROSS=1      只构建本机架构，不做 Universal
#   MACOS_SIGN_IDENTITY     Apple Developer ID Application 名称，存在时做正式签名
#   MACOS_INSTALLER_IDENTITY Apple Developer ID Installer 名称，存在时签 pkg
#
# 产物在 out/mac/，文件名形如 WhaleModelHub-1.4.0-macos-universal.dmg。
# 若没有 x86_64 工具链，会自动降级为 macos-arm64 / macos-x86_64，不会误标 Universal。
set -euo pipefail

cd "$(dirname "$0")/.."

VERSION="$(python3 scripts/version.py get)"
VERSION="${VERSION#v}"
HOST_ARCH="$(uname -m)"
case "$HOST_ARCH" in
  arm64|aarch64) NATIVE_TARGET="aarch64-apple-darwin"; NATIVE_ARCH="arm64" ;;
  x86_64) NATIVE_TARGET="x86_64-apple-darwin"; NATIVE_ARCH="x86_64" ;;
  *) echo "不支持的 macOS 架构: $HOST_ARCH" >&2; exit 1 ;;
esac

CARGO_BIN="${CARGO:-}"
if [ -z "$CARGO_BIN" ]; then
  if command -v cargo >/dev/null 2>&1; then
    CARGO_BIN="$(command -v cargo)"
  elif [ -x "$HOME/.cargo/bin/cargo" ]; then
    CARGO_BIN="$HOME/.cargo/bin/cargo"
  else
    echo "未找到 cargo，请先安装 Rust 或用 CARGO=/path/to/cargo 指定" >&2
    exit 1
  fi
fi
echo "使用 cargo: $CARGO_BIN"
"$CARGO_BIN" --version

OUT_DIR="out/mac"
STAGE="$OUT_DIR/stage"
APP="$OUT_DIR/WhaleModelHub.app"
rm -rf "$STAGE" "$APP"
mkdir -p "$STAGE" "$OUT_DIR"

echo "==> 构建本机架构 $NATIVE_TARGET"
"$CARGO_BIN" build --release --target "$NATIVE_TARGET"

BINARY="$OUT_DIR/whale-model-hub-$NATIVE_ARCH"
cp "target/$NATIVE_TARGET/release/whale-model-hub" "$BINARY"
chmod +x "$BINARY"

ARCH_LABEL="$NATIVE_ARCH"
if [ "${MACOS_SKIP_CROSS:-0}" != "1" ]; then
  OTHER_TARGET="x86_64-apple-darwin"
  OTHER_ARCH="x86_64"
  if [ "$NATIVE_TARGET" = "x86_64-apple-darwin" ]; then
    OTHER_TARGET="aarch64-apple-darwin"
    OTHER_ARCH="arm64"
  fi
  echo "==> 构建另一架构 $OTHER_TARGET"
  if ! "$CARGO_BIN" build --release --target "$OTHER_TARGET"; then
    echo "交叉编译失败，改用本机架构单包（不会误标 Universal）"
  else
    OTHER_BINARY="$OUT_DIR/whale-model-hub-$OTHER_ARCH"
    cp "target/$OTHER_TARGET/release/whale-model-hub" "$OTHER_BINARY"
    UNIVERSAL="$OUT_DIR/whale-model-hub-universal"
    lipo -create "$BINARY" "$OTHER_BINARY" -output "$UNIVERSAL"
    lipo -info "$UNIVERSAL"
    BINARY="$UNIVERSAL"
    ARCH_LABEL="universal"
  fi
fi

echo "==> 生成图标"
ICONSET="$STAGE/AppIcon.iconset"
mkdir -p "$ICONSET"
for s in 16 32 64 128 256 512; do
  sips -z "$s" "$s" scripts/logo.png --out "$ICONSET/icon_${s}x${s}.png" >/dev/null
done
ICON="$OUT_DIR/AppIcon.icns"
iconutil -c icns "$ICONSET" -o "$ICON"

echo "==> 打包 .app"
bash scripts/package_macos_app.sh "$BINARY" "$APP" "$VERSION" "$ICON"

if [ -n "${MACOS_SIGN_IDENTITY:-}" ]; then
  echo "==> 正式签名 .app"
  codesign --force --deep --options runtime --timestamp --sign "$MACOS_SIGN_IDENTITY" "$APP"
fi
codesign --verify --deep --strict "$APP" || true
plutil -lint "$APP/Contents/Info.plist"

NAME="WhaleModelHub-${VERSION}-macos-${ARCH_LABEL}"
DMG="$OUT_DIR/${NAME}.dmg"
ZIP="$OUT_DIR/${NAME}.app.zip"
PKG="$OUT_DIR/${NAME}.pkg"

# 外置盘 / 网络盘上 hdiutil、pkgbuild 可能因文件系统权限报「操作不被允许」。
# 统一在系统临时目录（APFS）里生成 DMG 与 pkg，成功后再拷回输出目录，保证可重复构建。
BUILD_TMP="$(mktemp -d /tmp/whale-package-XXXXXX)"
cleanup() { rm -rf "$BUILD_TMP"; }
trap cleanup EXIT

# exFAT/FAT 等文件系统会为目录复制自动生成 ._ AppleDouble 元数据，
# 混进 .app 会导致 DMG 里出现垃圾文件，统清一遍。
strip_apple_double() {
  find "$1" -name '._*' -delete 2>/dev/null || true
}

echo "==> 打包 .dmg（临时目录中转）"
STAGE_TMP="$BUILD_TMP/stage"
mkdir -p "$STAGE_TMP"
cp -R "$APP" "$STAGE_TMP/"
ln -s /Applications "$STAGE_TMP/Applications"
strip_apple_double "$STAGE_TMP"
hdiutil create -volname "Whale Model Hub" -srcfolder "$STAGE_TMP" -ov -format UDZO "$BUILD_TMP/app.dmg"
hdiutil verify "$BUILD_TMP/app.dmg" >/dev/null
cp "$BUILD_TMP/app.dmg" "$DMG"

echo "==> 打包 .app.zip（供应用内自动更新）"
ditto -c -k --sequesterRsrc --keepParent "$APP" "$ZIP"

echo "==> 打包 .pkg 安装器（临时目录中转）"
PKG_ARGS=(--component "$APP" --install-location /Applications --identifier com.whale.modelhub --version "$VERSION")
if [ -n "${MACOS_INSTALLER_IDENTITY:-}" ]; then
  PKG_ARGS+=(--sign "$MACOS_INSTALLER_IDENTITY")
fi
pkgbuild "${PKG_ARGS[@]}" "$BUILD_TMP/app.pkg"
cp "$BUILD_TMP/app.pkg" "$PKG"

echo ""
echo "macOS 安装包构建完成："
ls -lh "$DMG" "$ZIP" "$PKG"
echo ""
echo "上传到 GitHub Release 时三个文件都传：.dmg 用于拖拽安装，.pkg 用于双击安装，.app.zip 用于应用内自动更新。"
