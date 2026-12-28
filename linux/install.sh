#!/bin/sh
# Добавляет LanDrop в меню приложений текущего пользователя. Права администратора не нужны.
set -eu
cd "$(dirname "$0")"
data="${XDG_DATA_HOME:-$HOME/.local/share}"
bin="$HOME/.local/bin"
icons="$data/icons/hicolor/256x256/apps"

mkdir -p "$bin" "$icons" "$data/applications"
rm -f "$bin/landrop" # запущенную программу нельзя перезаписать, но можно заменить
cp landrop "$bin/landrop"
chmod 755 "$bin/landrop"
cp landrop.png "$icons/landrop.png"
cat > "$data/applications/landrop.desktop" <<END
[Desktop Entry]
Type=Application
Name=LanDrop
Comment=Передача файлов в локальной сети
Exec="$bin/landrop"
Icon=landrop
StartupWMClass=landrop
Categories=Network;FileTransfer;
END
echo "Готово: LanDrop появился в меню приложений."
