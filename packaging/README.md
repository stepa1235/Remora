# Сборка пакетов Remora

Все сценарии упаковки запускаются из корня проекта без прав администратора. Используйте обычные сборки `cargo build --release --locked` без флага `smoke`. Сверьте версию в `Cargo.toml` и исходники на обеих системах. Для сценариев Python требуется версия 3.11 или новее.

## Переносимые архивы

```sh
python3 packaging/portable.py --linux target/release/remora --out dist
python3 packaging/portable.py --windows path/to/remora.exe --out dist
```

Для одной платформы достаточно одной команды. Сценарий проверяет архитектуру файлов и сравнивает содержимое архивов с исходниками. ZIP содержит клиент Windows, документацию и лицензию. В Linux tar.gz также входят значок и сценарий установки в профиль пользователя. Если задана переменная `CARGO_TARGET_DIR`, используйте её путь вместо `target`.

## Установщик для Windows x64

Подготовьте EXE на Windows под MSVC или с помощью кросс-компилятора MinGW. Для автономной сборки MSVC в PowerShell до запуска Cargo задайте

```powershell
$env:CARGO_TARGET_X86_64_PC_WINDOWS_MSVC_RUSTFLAGS = "-C target-feature=+crt-static"
cargo build --release --locked --target x86_64-pc-windows-msvc
```

На Linux установите msitools и wixl. Передайте путь к подготовленному EXE.

```sh
python3 packaging/windows/build-msi.py path/to/remora.exe --out-dir dist
```

Сценарий проверит архитектуру, версию, параметры установки и ярлык, распакует MSI и сравнит файлы. Установщик добавляет ярлык Remora в меню «Пуск». Клиент и лицензия размещаются в `%LOCALAPPDATA%\Programs\Remora`. Автозапуск включается в настройках самого клиента.

## DEB, RPM и AppImage

Для DEB и RPM нужны binutils, desktop-file-utils, dpkg-deb, rpmbuild, rpm, rpm2cpio и cpio. Для AppImage см. [инструкцию сборки и проверки runtime](linux/appimage/README.md).

```sh
bin="${CARGO_TARGET_DIR:-target}/release/remora"
python3 packaging/linux/deb-rpm/build.py "$bin" dist
packaging/linux/appimage/build.sh "$bin" dist
```

Сценарии распаковывают пакеты и проверяют вложенные файлы. Для DEB и RPM зависимости определяются по ELF и списку динамически загружаемых библиотек. Требования к glibc зависят от окружения сборки. Проверьте запуск на самой старой поддерживаемой системе. Для звука на Linux нужны утилиты `pacat` и `parec`.

## Arch Linux

В [PKGBUILD](arch/PKGBUILD) закреплены идентификатор коммита исходников и контрольная сумма архива GitHub. Для нового выпуска обновите оба значения и `pkgver`. В каталоге с PKGBUILD выполните

```sh
cd packaging/arch
makepkg
pacman -Qip ./*.pkg.tar.zst
```

На стадии подготовки Cargo загружает зависимости по Cargo.lock. Затем сборка и тесты проходят с `--frozen`. Для установки пакета используйте штатный менеджер пакетов Arch.

## Перед распространением

Соберите обе платформы из одной версии, запустите [проверки](../TESTING.md), сохраните исходники и лицензии. Для контроля целостности артефактов выполните в каталоге с готовыми пакетами

```sh
sha256sum --check SHA256SUMS
```

Контрольные суммы помогают обнаружить повреждение файлов. Подпись издателя в этих предварительных сборках отсутствует.
