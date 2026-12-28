#!/bin/sh
# Собирает из target/LanDrop.app образ, в котором LanDrop перетаскивают в «Программы». Сначала запустите mac/build.sh.
# Расположение значков в окне хранит mac/dmg-window.DS_Store.
set -eu
cd "$(dirname "$0")/.."
out="${1:-target/LanDrop-mac.dmg}"
root=target/dmg
rm -rf "$root"
mkdir -p "$root"
ditto target/LanDrop.app "$root/LanDrop.app"
ln -s /Applications "$root/Applications"
cp mac/dmg-window.DS_Store "$root/.DS_Store"
# На GitHub hdiutil иногда отвечает «Resource busy», повтор помогает.
for try in 1 2 3; do
  hdiutil create -volname LanDrop -srcfolder "$root" -fs HFS+ -format UDZO -ov "$out" && break
  [ "$try" -lt 3 ] || exit 1
  sleep 5
done
rm -rf "$root"
echo "Готово: $out"
