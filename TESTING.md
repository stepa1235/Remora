# Проверка Remora

Сборка с `--features smoke` заменяет экран и звук синтетическими данными, а команды ввода записывает в память. Её сетевые адреса ограничены loopback. Она не предназначена для обычных сеансов. После теста соберите клиент без флага smoke.

## Базовые проверки

```sh
cargo fmt --all -- --check
cargo clippy --locked --all-targets -- -D warnings
cargo test --release --locked
cargo test --release --locked --features smoke
```

Первый набор включает проверку конфигурации, ограничений декодера, кодеков, очереди ввода, сверки кодов и двусторонней передачи. На Windows тест автозапуска использует временную папку. Проверки с внешними зависимостями помечены `ignored` и запускаются отдельно.

## Сеанс с двумя окнами

```sh
cargo run --release --locked --features smoke -- --smoke
cargo run --release --locked --features smoke -- --smoke --control --audio --panel=1
cargo run --release --locked --features smoke -- --smoke --ipv6 --english --panel=2
cargo run --release --locked --features smoke -- --smoke --control --audio --reject
cargo run --release --locked --features smoke -- --smoke --early-reject
cargo run --release --locked --features smoke -- --smoke --withdraw
```

Сценарии проверяют просмотр без управления, совпадение кодов и отсутствие передачи до второго подтверждения. Дополнительные флаги включают синтетический ввод и Opus. Проверяются клавиша F8, отзыв разрешений без завершения видео, отказ на разных шагах и очистка кадра после остановки. Чтобы сохранить снимки окон самого теста, укажите папку в `REMORA_SNAPSHOTS`.

### Совместимость двух процессов

```sh
cargo build --release --locked --features smoke
python3 tests/interop.py --host target/release/remora --viewer target/release/remora
```

Аргументы указывают пути к двум тестовым сборкам. Можно передать разные исполняемые файлы. Сценарий запускает их на одном компьютере, сверяет коды через стандартные потоки и подтверждает тестовый сеанс только при совпадении. Затем проверяет видео, звук, синтетический ввод, отзыв разрешений и завершение на обеих сторонах. Вызов с `--nvenc` дополнительно требует аппаратного кодирования.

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

Для звука нужны Python 3, Rust, PipeWire с модулем Pulse, WirePlumber и утилиты pactl, pacat и parec. Тест использует отдельный сервер с единственным виртуальным стереовыходом и его монитором.

```sh
python3 tests/pipewire-loopback.py
```

## Проверка на двух компьютерах

1. Соберите обычные клиенты через `cargo build --release --locked`. Начните с одной доверенной сети и нейтрального тестового рабочего стола. Не показывайте пароли или личные данные.
2. Проверьте подключения в обе стороны между Linux и Windows. Повторите между двумя Windows и двумя Linux. Для каждой пары проверьте отказ, просмотр, отдельное разрешение звука и отдельное разрешение управления.
3. Проверьте клавиши, перемещение и отпускание кнопок мыши при потере фокуса. Отзовите управление во время сеанса. Убедитесь, что после повторного подключения оба разрешения снова выключены.
4. Для замеров используйте движущееся содержимое при выбранной частоте монитора. Запишите разрешение, фактический кодек, FPS, битрейт, загрузку CPU/GPU и наличие задержек звука. Сравните с отключённым NVENC.
5. Если между сетями есть прямой маршрут, повторите проверку по нему. Не публикуйте IP-адреса и коды сессий в отчёте. При отсутствии маршрута подключение в этой версии может быть недоступно.
