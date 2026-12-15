#!/usr/bin/env bash
# 把编译好的二进制打包成 macOS .app 应用包。
# 用法: bash scripts/package_macos_app.sh <binary_path> <output_app_path> [version] [icon.icns]
# 例:   bash scripts/package_macos_app.sh out/mac/whale-model-hub-universal out/mac/WhaleModelHub.app 1.4.0
set -euo pipefail

BIN="${1:?需要二进制路径}"
OUT="${2:?需要输出 .app 路径}"
VERSION="${3:-}"
ICON_SRC="${4:-}"
APP_NAME="$(basename "$OUT" .app)"

if [ ! -f "$BIN" ]; then
  echo "找不到二进制: $BIN" >&2
  exit 1
fi
if [ -z "$VERSION" ]; then
  VERSION="$(python3 "$(dirname "$0")/version.py" get 2>/dev/null || echo 0.0.0)"
fi
VERSION="${VERSION#v}"

rm -rf "$OUT"
mkdir -p "$OUT/Contents/MacOS" "$OUT/Contents/Resources"

cp "$BIN" "$OUT/Contents/MacOS/whale-model-hub"
chmod +x "$OUT/Contents/MacOS/whale-model-hub"

cat > "$OUT/Contents/Info.plist" <<PLIST
<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
  <key>CFBundleName</key><string>${APP_NAME}</string>
  <key>CFBundleDisplayName</key><string>Whale Model Hub</string>
  <key>CFBundleIdentifier</key><string>com.whale.modelhub</string>
  <key>CFBundleVersion</key><string>${VERSION}</string>
  <key>CFBundleShortVersionString</key><string>${VERSION}</string>
  <key>CFBundlePackageType</key><string>APPL</string>
  <key>CFBundleExecutable</key><string>whale-model-hub</string>
  <key>LSMinimumSystemVersion</key><string>11.0</string>
  <key>LSUIElement</key><true/>
  <key>NSHighResolutionCapable</key><true/>
  <key>CFBundleIconFile</key><string>AppIcon</string>
</dict>
</plist>
PLIST

# 在 exFAT/FAT 等外置盘上，cp 会为目录自动生成 ._ AppleDouble 元数据，
# 混进 .app 会让 zip/dmg 分发出垃圾文件。统一清理。
find "$OUT" -name '._*' -delete 2>/dev/null || true

if [ -n "$ICON_SRC" ] && [ -f "$ICON_SRC" ]; then
  cp "$ICON_SRC" "$OUT/Contents/Resources/AppIcon.icns"
else
  # 从内嵌 logo 生成 .icns：用 macOS 原生 sips + iconutil，不依赖 Python 图像库。
  WORK="$(mktemp -d)"
  trap 'rm -rf "$WORK"' EXIT

  python3 - "$WORK/logo.png" <<'PY'
import base64, re, sys, pathlib
src = pathlib.Path("src/logo_data.rs").read_text()
m = re.search(r'LOGO_PNG_BASE64[^"]*"([^"]+)"', src)
if not m:
    sys.exit("无法从 logo_data.rs 提取 logo base64")
pathlib.Path(sys.argv[1]).write_bytes(base64.b64decode(m.group(1)))
PY

  ICONSET="$WORK/AppIcon.iconset"
  mkdir -p "$ICONSET"
  for sz in 16 32 128 256 512; do
    dbl=$((sz * 2))
    sips -z "$sz" "$sz" "$WORK/logo.png" --out "$ICONSET/icon_${sz}x${sz}.png" >/dev/null
    sips -z "$dbl" "$dbl" "$WORK/logo.png" --out "$ICONSET/icon_${sz}x${sz}@2x.png" >/dev/null
  done
  iconutil -c icns "$ICONSET" -o "$OUT/Contents/Resources/AppIcon.icns"
fi

# 图标等文件复制可能再次产生 ._，codesign 前最后清一遍，保证分发包干净。
find "$OUT" -name '._*' -delete 2>/dev/null || true

# 临时签名（ad-hoc）：避免部分 macOS 版本把目录复制出来的应用标记为已损坏。
# 正式分发仍需 Apple Developer ID 签名与公证，见 README。
if command -v codesign >/dev/null 2>&1; then
  codesign --force --deep --sign - "$OUT" >/dev/null 2>&1 || true
fi

# codesign 在外置盘上也可能生成 ._，签名后再清一次作为最终保证。
find "$OUT" -name '._*' -delete 2>/dev/null || true

echo "已打包: $OUT (版本 $VERSION)"
