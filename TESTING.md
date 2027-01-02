# Проверка Remora

[English](TESTING.en.md) · [Руководство](README.md)

Сборка с `--features smoke` заменяет экран и звук синтетическими данными, а команды ввода записывает в память. Её сетевые адреса ограничены loopback. Она не предназначена для обычных сеансов. После теста соберите клиент без флага smoke.

## Базовые проверки

```sh
cargo fmt --all -- --check
cargo clippy --locked --all-targets -- -D warnings
cargo test --release --locked
cargo test --release --locked --features smoke
```

Первый набор включает проверку конфигурации, ограничений декодера, кодеков, очереди ввода, сверки кодов и двусторонней передачи. На Windows тест автозапуска использует временную папку. Проверки с внешними зависимостями помечены `ignored` и запускаются отдельно.

## Проверка обновлений

По умолчанию тесты используют локальные примеры ответов. Они проверяют исключение черновиков и тестовых версий, сравнение версий, срок хранения и принудительное обновление. Для отдельной проверки публичного адреса GitHub с доступом к интернету выполните

```sh
cargo test --release --locked updates::tests::official_release_feed -- --ignored --exact --nocapture
```

Пустой список стабильных выпусков допустим. Отключите автоматическую проверку в обычной сборке и перезапустите её. Проверьте сохранение выбора и ручную проверку кнопкой «Проверить сейчас». Сборка `smoke` не выполняет запросы обновлений.

## Одноразовые ID и ссылки

Клиентские тесты проверяют форматы адресов, неверные и старые ссылки, отсутствие перехода на прямой режим при ошибке ключа и отмену во время сетевого запроса. Для серверных тестов нужен Go 1.24 или новее. Тесты запускают локальный обработчик, используют тестовые адреса и не обращаются к рабочему каталогу.

```sh
(cd server && go vet ./... && go test -race -count=1 ./...)
```

Выбор адреса сервера можно проверить без выхода в интернет. Тесты моделируют задержку первого ответа, недоступность второго адреса, отмену поиска, истекший кэш и ошибки обоих адресов. Операции с ID в этих проверках отсутствуют.

```sh
cargo test --release --locked directory::official::paths
```

Следующие проверки обращаются к официальному серверу и используют ваш внешний IPv4. Первая создаёт два временных ID и проверяет однократное получение адреса, уведомление владельца и отзыв. Вторая проверяет обе стороны обмена UDP-адресами. Третья проверяет обе комбинации нового и прежнего клиента на уровне запросов. Для последних двух нужен доступ к UDP 48954. Эти проверки не запускают показ экрана или TCP-сервер.

```sh
cargo test --release --locked directory::official::tests::official_temporary_id -- --ignored --exact
cargo test --release --locked directory::official::tests::official_udp_candidates -- --ignored --exact
cargo test --release --locked directory::official::tests::official_legacy_compatibility -- --ignored --exact
```

Сервис допускает шесть запросов на создание ID с одного IP за минуту. Эти три проверки вместе запрашивают пять ID. Если лимит исчерпан, дождитесь следующей минуты.

### Две сети за NAT

[Изолированный стенд](tests/nat-lab/README.md) запускает два клиента и узел согласования в трёх отдельных сетях Linux. Два виртуальных роутера меняют порты и блокируют неожиданные входящие пакеты. Тест сверяет коды, проверяет передачу 128 КиБ и ответ напрямую. В режиме `REMORA_NAT_LOSS=1` после первых десяти пакетов стенд отбрасывает каждую шестнадцатую датаграмму QUIC. Внешняя сеть и физические устройства недоступны. Стенд моделирует один вариант поведения NAT. Для проверки конкретных провайдеров нужны два реальных подключения.

## Сеанс с двумя окнами

```sh
cargo run --release --locked --features smoke -- --smoke
cargo run --release --locked --features smoke -- --smoke --control --audio --panel=1
cargo run --release --locked --features smoke -- --smoke --ipv6 --english --panel=2
cargo run --release --locked --features smoke -- --smoke --control --audio --reject
cargo run --release --locked --features smoke -- --smoke --early-reject
cargo run --release --locked --features smoke -- --smoke --withdraw
cargo run --release --locked --features smoke -- --smoke --invite --ipv6 --audio
cargo run --release --locked --features smoke -- --smoke --invite --reject
cargo run --release --locked --features smoke -- --smoke --id --control --audio
cargo run --release --locked --features smoke -- --smoke --id --early-reject
cargo run --release --locked --features smoke -- --smoke --id --quic --audio --control
cargo run --release --locked --features smoke -- --smoke --id --quic --early-reject
cargo run --release --locked --features smoke -- --smoke --id --quic --udp-blocked --control
cargo run --release --locked --features smoke -- --smoke --portal
cargo run --release --locked --features smoke -- --smoke --portal --id --quic --control --audio
cargo run --release --locked --features smoke -- --smoke --portal --control --portal-view-only
cargo run --release --locked --features smoke -- --smoke --portal --control --audio --portal-cancel
```

Флаг `--portal` имитирует системный диалог и не обращается к рабочему столу. До выбора монитора в обоих окнах отсутствуют видео, звук и ввод. С `--portal-view-only` клиент получает изображение, но счётчик ввода остаётся нулевым. С `--portal-cancel` зритель отменяет запрос во время выбора экрана, после чего оба окна возвращаются в начало без передачи данных.

В режиме smoke параметр `--id` использует каталог в памяти процесса, а `--invite` создаёт ссылку на локальный интерфейс. Флаг `--quic` проверяет согласование и поток через QUIC. Флаг `--udp-blocked` имитирует недоступный путь между участниками после успешной проверки UDP и требует перехода на прямой TCP с тем же приглашением.

Сценарии проверяют просмотр без управления, совпадение кодов и отсутствие передачи до второго подтверждения. Дополнительные флаги включают синтетический ввод и Opus. Проверяются клавиша F8, отзыв разрешений без завершения видео, отказ на разных шагах и очистка кадра после остановки. Чтобы сохранить снимки окон самого теста, укажите папку в `REMORA_SNAPSHOTS`.

При разрешённом управлении тест использует события окна Slint. Проверяется движение без зажатой кнопки, отпускание нажатой клавиши при потере фокуса и отсутствие событий ввода после восстановления фокуса до следующего клика.

### Совместимость двух процессов

```sh
cargo build --release --locked --features smoke
python3 tests/interop.py --host target/release/remora --viewer target/release/remora
```

Аргументы указывают пути к двум тестовым сборкам. Можно передать разные исполняемые файлы. Сценарий запускает их на одном компьютере, сверяет коды через стандартные потоки и подтверждает тестовый сеанс только при совпадении. Затем проверяет видео, звук, синтетический ввод, отзыв разрешений и завершение на обеих сторонах. Вызов с `--nvenc` дополнительно требует аппаратного кодирования.

## Адаптация видео к каналу

[Стенд Linux](tests/link-lab/README.md) запускает два синтетических клиента в Xvfb в изолированной сети TCP. Нужны Bubblewrap, iproute2, Bash, GNU coreutils, Xvfb, Python 3.11 или новее и локальный IPv6. Запускайте от обычного пользователя. Первая команда проверяет программный кодировщик. Дополнительная проверка NVIDIA требует совместимой видеокарты и драйвера.

```sh
cargo test --release --locked video::tests::software_lowers_and_restores_rate_in_one_gop -- --exact --nocapture
cargo test --release --locked video::tests::nvenc_lowers_and_restores_rate_in_one_gop -- --ignored --exact --nocapture
cargo build --release --locked --features smoke
binary=$(realpath -e "${CARGO_TARGET_DIR:-target}/release/remora")
tests/link-lab/run.sh "$binary" --small --rtt-ms 130
tests/link-lab/run.sh "$binary" --game --rtt-ms 50 --mbps 4
tests/link-lab/run.sh "$binary" --game --rtt-ms 50 --mbps 2 --recover
```

Сравнивайте FPS зрителя при одинаковом разрешении в нескольких запусках. Строки `STATS` показывают фактические разрешение и битрейт. В `LINK` указаны отклик в миллисекундах, целевой битрейт в кбит/с и ограничение кадров в пути. В режиме `--recover` через четыре секунды после начала видео снимается ограничение скорости с сохранением задержки. Проверьте восстановление битрейта и размера изображения, возможность завершить сеанс на каждой стороне и очистку кадра. Стенд моделирует TCP на одном компьютере. QUIC, задержку монитора и поведение домашних сетей проверяйте отдельно.

## NVIDIA и измерение производительности

```sh
cargo test --release --locked nvenc::tests::hardware_roundtrip -- --ignored --nocapture
cargo test --release --locked video::bench::nvenc_profiles -- --ignored --nocapture --test-threads=1
cargo run --release --locked --features smoke -- --smoke --game --nvenc --control --audio
cargo run --release --locked --features smoke -- --smoke --detail --nvenc --control --audio
```

Первый тест проверяет обмен с драйвером. Второй по отдельности измеряет время кодирования RGB в H.264 и декодирования в RGB на движущейся тестовой сцене. Он выводит медиану, 95-й процентиль и долю кадров, вышедших за бюджет. Последние две команды проверяют два локальных клиента, включая передачу, шифрование, декодирование и обновление кадра в интерфейсе. Счётчик зрителя отражает скорость обработки видео. Частота вывода монитора и сквозная задержка до экрана этим способом не измеряются.

## Изолированные устройства Linux

Для X11 используйте отдельный Xvfb с XTEST, RandR и XFixes. Тест проверит процесс на другом конце сокета до захвата и ввода.

```sh
env -u WAYLAND_DISPLAY -u WAYLAND_SOCKET XDG_SESSION_TYPE=x11 REMORA_TEST_XVFB=1 \
  xvfb-run -a -s "-screen 0 1920x1080x24" \
  cargo test --release --locked linux_capture::xvfb::capture_and_release -- --exact --ignored
```

Для Wayland на Arch Linux нужны bubblewrap, Sway, wtype и Python 3. Сценарий запускает Sway с одним виртуальным монитором в отдельном пространстве имён, без физического ввода, GPU и пользовательских сокетов.

```sh
binary=$(cargo test --release --locked --no-run --message-format=json | \
  python3 -c 'import json,sys; print(next(m["executable"] for m in map(json.loads,sys.stdin) if m.get("executable") and m["target"]["name"] == "remora"))')
tests/wayland-headless.sh "$binary" linux_capture::wayland::headless_screencopy --ignored --exact
```

Для ScreenCast и RemoteDesktop обычные тесты создают частную шину D-Bus. Они проверяют выбор монитора, полный и частичный доступ, выключение управления, отмену запроса, смену владельца портала и остановку при зависшем вызове ввода.

```sh
cargo test --release --locked linux_capture::portal
cargo test --release --locked media::access
```

В отдельном тесте PipeWire работает с синтетическим источником 320×180 в Bubblewrap. Сценарий проверяет просмотр и управление. Указатель должен попасть в край логической области 1920×1080 независимо от размера видеокадра. После отзыва управления должен прийти следующий кадр, после отзыва доступа к экрану чтение должно завершиться. Нужны компилятор C, pkg-config, заголовки PipeWire и SPA, dbus-daemon, pw-dump, pw-link и Python 3. Используйте тестовый бинарник из предыдущего блока. Сценарий рассчитан на пути системных библиотек Arch Linux.

```sh
for format in '' --rgbx --bgra --rgba --still; do
    tests/pipewire-screen/run.sh $format "$binary" \
        linux_capture::pipewire::tests::isolated_video \
        linux_capture::portal::tests::isolated_portal_video \
        --exact --ignored --test-threads=1
done
```

Дополнительный тест запускает два обычных клиента на разных виртуальных экранах внутри изолированной сети. Нужны bubblewrap, Xvfb, libX11, libXtst, iproute2, util-linux, компилятор C и Python 3. Проверяются совпадение кодов, отсутствие видео до двух подтверждений, копирование ссылки, изменение изображения, отзыв управления и закрытие порта.

```sh
cargo build --release --locked
tests/x11-session/run.sh "$(realpath -e "${CARGO_TARGET_DIR:-target}/release/remora")"
```

Для звука нужны Python 3, Rust, PipeWire с модулем Pulse, WirePlumber и утилиты pactl, pacat и parec. Тест использует отдельный сервер с единственным виртуальным стереовыходом и его монитором.

```sh
python3 tests/pipewire-loopback.py
```

## Проверка на двух компьютерах

1. Соберите обычные клиенты через `cargo build --release --locked`. Начните с одной доверенной сети и нейтрального тестового рабочего стола. Не показывайте пароли или личные данные.
2. Проверьте подключения в обе стороны между Linux и Windows. Повторите между двумя Windows и двумя Linux. Для каждой пары проверьте отказ, просмотр, отдельное разрешение звука и отдельное разрешение управления.
3. Проверьте клавиши, перемещение и отпускание кнопок мыши при потере фокуса. Отзовите управление во время сеанса. Убедитесь, что после повторного подключения оба разрешения снова выключены.
4. Для замеров используйте движущееся содержимое при выбранной частоте монитора. Запишите разрешение, фактический кодек, FPS, битрейт, загрузку CPU/GPU и наличие задержек звука. Сравните с отключённым NVENC.
5. Для разных сетей запросите новый ID. На экране сверки отметьте протокол (`QUIC` или `TCP`). Проверьте согласие с обеих сторон и отказ до выдачи разрешений. Поменяйтесь ролями. Если соединение не удалось, не отключайте межсетевой экран. Укажите версию программы, операционную систему, направление подключения и текст ошибки. Не публикуйте IP-адреса, ID, ссылки и коды сессий в отчёте.

### GNOME и KDE на Wayland

Проверьте сначала обычный показ, затем создайте новый сеанс на двух клиентах 0.8 или новее. Явно разрешите управление в Remora и в диалоге системы. Если диалог позволяет выдать только часть прав, убедитесь, что при этом остаётся только просмотр. Отдельно проверьте отмену диалога и отзыв показа через системную панель.

Смените разрешение видео и масштаб рабочего стола между сеансами. Подведите указатель к углам выбранного монитора. Проверьте щелчки, прокрутку и ввод на пустом тестовом документе. Отзовите управление во время нажатия кнопки мыши. Кнопка должна отпуститься, а показ — продолжиться.
