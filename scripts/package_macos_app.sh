#!/usr/bin/env bash
# 把编译好的二进制打包成 macOS .app 应用包。
# Universal 二进制由调用方用 lipo 合成好后传入。
# 用法: bash scripts/package_macos_app.sh <binary_path> <output_app_path>
# 例:   bash scripts/package_macos_app.sh out/mac/whale-model-hub-universal out/mac/WhaleModelHub.app
set -euo pipefail

BIN="${1:?需要二进制路径}"
OUT="${2:?需要输出 .app 路径}"
APP_NAME="$(basename "$OUT" .app)"

if [ ! -f "$BIN" ]; then
  echo "找不到二进制: $BIN" >&2
  exit 1
fi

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
  <key>CFBundleVersion</key><string>1.0.0</string>
  <key>CFBundleShortVersionString</key><string>1.0.0</string>
  <key>CFBundlePackageType</key><string>APPL</string>
  <key>CFBundleExecutable</key><string>whale-model-hub</string>
  <key>LSMinimumSystemVersion</key><string>11.0</string>
  <key>LSUIElement</key><true/>
  <key>NSHighResolutionCapable</key><true/>
  <key>CFBundleIconFile</key><string>AppIcon</string>
</dict>
</plist>
PLIST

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

echo "已打包: $OUT"
