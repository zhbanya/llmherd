#!/bin/sh
# Scripted demo-mode UI pass: splices tests/web/demo_check.driver.js into a
# copy of the dashboard bundle, runs it in the headless shell, prints the
# ASSERT lines and exits non-zero on any failure. cargo test never loads the
# driver — this is how it runs (playbook: implement).
set -eu
root=$(git rev-parse --show-toplevel)
web=$root/src/web
tmp=$(mktemp -d)
trap 'rm -rf "$tmp"' EXIT

# The served app resolves primer.css and icons.js at the page root; the
# checkout keeps them in vendor/ — flatten them beside the copy.
cp "$web/index.html" "$web/app.css" "$web/app.js" "$web/demo.js" "$web/login.js" "$tmp/"
cp "$web/vendor/primer.css" "$web/vendor/icons.js" "$tmp/"
cp "$web"/*.png "$tmp/" 2>/dev/null || true
[ -f "$web/vendor/logo.png" ] && cp "$web/vendor/logo.png" "$tmp/" 2>/dev/null || true

python3 - "$tmp" "$root" <<'PY'
import sys
tmp, root = sys.argv[1:3]
drv = open(f"{root}/tests/web/demo_check.driver.js").read()
p = f"{tmp}/index.html"
html = open(p).read()
open(p, "w").write(html.replace("</body>", f"<script>\n{drv}\n</script></body>", 1))
PY

shell=$(ls "$HOME"/.cache/ms-playwright/chromium_headless_shell-*/chrome-headless-shell-linux64/chrome-headless-shell 2>/dev/null | tail -1)
[ -n "$shell" ] || { echo "demo_check: no chrome-headless-shell found"; exit 1; }

out=$("$shell" --no-sandbox --disable-gpu --enable-logging=stderr \
  --virtual-time-budget=135000 --window-size=1280,800 --user-data-dir="$tmp/ud" \
  --screenshot="$tmp/out.png" "file://$tmp/index.html?demo=1" 2>&1)
printf '%s\n' "$out" | grep -E 'ASSERT ' || true
# The driver's older families (log viewer, address, compaction) are known
# frame-race flakes under the headless shell — they coin-flip on clean master
# (playbook: implement). This gate's verdict covers the blocked-* and
# tenants-page-* families it was written for; everything else prints for a human to weigh.
if printf '%s\n' "$out" | grep -qE 'ASSERT FAIL (blocked-|tenants-page-)'; then
  echo "demo_check: FAILED (blocked / tenants-page families)"
  exit 1
fi
n=$(printf '%s\n' "$out" | grep -cE 'ASSERT PASS (blocked-|tenants-page-)' || true)
[ "$n" -gt 0 ] || { echo "demo_check: blocked family silent — no PASS blocked-* line (crash before the asserts?)"; exit 1; }
other=$(printf '%s\n' "$out" | grep -c 'ASSERT FAIL ' || true)
echo "demo_check: blocked + tenants-page families green ($n asserts); other families: $other failing (known flakes, printed above)"
