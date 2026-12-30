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
Exec="$bin/landrop" %F
Icon=landrop
StartupWMClass=landrop
Categories=Network;FileTransfer;
END

# «Отправить через LanDrop» в меню файла: GNOME (раздел «Сценарии»), Cinnamon и KDE.
for manager in nautilus nemo; do
  mkdir -p "$data/$manager/scripts"
  printf '#!/bin/sh\nexec "%s" "$@"\n' "$bin/landrop" > "$data/$manager/scripts/Отправить через LanDrop"
  chmod 755 "$data/$manager/scripts/Отправить через LanDrop"
done
mkdir -p "$data/kio/servicemenus"
cat > "$data/kio/servicemenus/landrop.desktop" <<END
[Desktop Entry]
Type=Service
ServiceTypes=KonqPopupMenu/Plugin
MimeType=all/all;
Actions=send;

[Desktop Action send]
Name=Отправить через LanDrop
Icon=landrop
Exec="$bin/landrop" %F
END
chmod 755 "$data/kio/servicemenus/landrop.desktop" # иначе KDE его не покажет
echo "Готово: LanDrop появился в меню приложений и в меню файлов."
