#!/bin/sh
# Добавляет LanDrop в меню приложений текущего пользователя. Права администратора не нужны.
# Им же обновляет себя установленный LanDrop.
set -eu
cd "$(dirname "$0")"
data="${XDG_DATA_HOME:-$HOME/.local/share}"
bin="$HOME/.local/bin"
icons="$data/icons/hicolor/256x256/apps"

mkdir -p "$bin" "$icons" "$data/applications"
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

# Имя иконки прежнее, поэтому сама система не заметит, что картинка новая.
touch "$data/icons/hicolor"
rm -f "${XDG_CACHE_HOME:-$HOME/.cache}/icon-cache.kcache"
busctl --user emit /KIconLoader org.kde.KIconLoader iconChanged i 0 2>/dev/null || true # KDE: панель, меню и заголовки окон

# В самом конце: если что-то выше не удалось, остаётся прежняя программа. Запущенную нельзя перезаписать, но можно заменить.
cp landrop "$bin/.landrop-new"
chmod 755 "$bin/.landrop-new"
mv -f "$bin/.landrop-new" "$bin/landrop"
echo "Готово: LanDrop появился в меню приложений и в меню файлов."
