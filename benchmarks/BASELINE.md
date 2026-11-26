# Предварительный baseline перед managed mode

Актуальный managed-замер, включая nginx и 10 минут polling:
[26 ноября 2026](MANAGED-2026-11-26.md). Ниже сохранена история baseline.

Дополнение 25 ноября 2026: после реализации managed blue/green release + strip
составляет **1 887 560 bytes (около 1,80 MiB)**, SHA256
`61ccffbe08eecc40f37cb0ef9c34aa3d36087c21637ea7299c5bfd299eff5e8f`.
Локальный артефакт: `/tmp/git-sync-managed-updates.rHs8Tr`.
Это отдельный замер размера новой версии; приведённые ниже RSS/CPU относятся
только к исходной sync-only версии. Полный managed RSS/CPU ещё не измерен.

Дата: 2026-10-29 UTC. Это **sync-only preliminary**, не приёмка бюджетов
managed nginx/app и не 10-минутный idle-тест существующего live-стенда.
Python live-harness не запускался; production nginx/systemd не менялись.

## Артефакт и среда

- Исходная точка: HEAD `93efd2354da3a0ba04e56939ec416f5050f07959`;
  рабочее дерево уже содержало незакоммиченные изменения. HEAD сам по себе
  не воспроизводит точный снимок; эталон идентифицируется хешем бинарника.
- `cargo build --release --offline`, затем отдельная копия и `strip`.
  Копия заморожена до подключения новых managed-модулей:
  `/tmp/git-sync-baseline-before-managed/agent`.
- SHA256: `2cc7d3f3fbbb89531fd0a51faf30028f302d44330cb4aa28059c39b0464f1592`.
- Linux x86_64 GNU PIE ELF, stripped: **1 642 256 bytes (1.566 MiB)**.
- Динамические зависимости: `libgcc_s.so.1`, `libc.so.6`,
  `/lib64/ld-linux-x86-64.so.2`; также виртуальный `linux-vdso.so.1`.
- Arch Linux, kernel `7.2.3-arch1-2`; AMD Ryzen 7 7735HS, 16 logical CPUs.
  Rust/Cargo 1.93.1, Git 2.55.0, glibc 2.44; доступен nginx 1.30.4.
  В текущем cgroup и доступных предках CPU/memory limits = `max`.

## Воспроизведение

Из корня проекта (shell + системные Linux/GNU инструменты, без новых crates):

```sh
# Из корня репозитория, рядом с Cargo.toml
cargo build --release --offline
./benchmarks/sync-idle.sh ./target/release/git-sync 600 20
```

Для повторения именно старой версии передать замороженную копию вместо
`target/release/git-sync`. Скрипт копирует и strip-ует бинарник в новый
приватный `/tmp/git-sync-idle.*`, создаёт собственный bare remote и checkout,
делает один commit (26 bytes payload, 3 loose objects / 12 KiB), запускает
legacy sync-only с polling 10s без deploy/hooks/app/nginx. Fetch/reset
пользовательского checkout не выполняются. TERM/INT/EXIT завершают и reap-ят
только запущенный скриптом PID агента; агент владеет своими Git-командами.
Raw data сохраняются в `/tmp`, в Git их добавлять не требуется.

После 20s прогрева RSS и PSS берутся из `/proc/PID/status` и `smaps_rollup`
каждую секунду. CPU = разница `utime+stime+cutime+cstime` из `/proc/PID/stat`,
делённая на `CLK_TCK` и фактическое время `/proc/uptime`, в % одного ядра.
`cutime/cstime` включают уже собранные дочерние Git-процессы и учитываемых
ими потомков; CPU ещё работающего ребёнка попадёт после его reap.
На границах окна возможна погрешность учёта, дискретность CPU — один tick.
Снимки процессов показывают агент и прямых детей на границах окна, не
исчерпывающий список краткоживущих Git. RSS Git не суммируется с RSS агента;
память дочерних процессов и пиковая стоимость deploy здесь не измерены.

## Короткий результат

Команда текущего скрипта:

```sh
./benchmarks/sync-idle.sh /tmp/git-sync-baseline-before-managed/agent 60 20
```

Raw: `/tmp/git-sync-idle.mm0Bmnj8/` (`environment.txt`, `fixture.txt`,
`samples.tsv`, `summary.txt`, `processes-{0,60}.txt`, `agent.log`).
61 samples за **60.59s** после прогрева 20s; `CLK_TCK=100`.

| Метрика | Preliminary |
| --- | --- |
| RSS агента min / mean / max | 3672 / 3672 / 3672 KiB |
| PSS агента min / mean / max | 1652 / 1652.82 / 1653 KiB |
| CPU агента | 2 ticks = 0.02 CPU seconds |
| CPU завершившихся детей | 17 ticks = 0.17 CPU seconds |
| CPU суммарно | 0.3136% одного ядра |
| Постоянные процессы fixture | один агент; на обоих снимках детей нет |
| App / nginx | не запускались, стоимость не измерена |

Проверка `bash -n` и полный короткий прогон завершились успешно; агент
остановлен и собран скриптом. Один ранний пробный прогон был отброшен из-за
редактирования исполнявшегося shell-файла; он не входит в эти цифры.

Измерение включает polling на локальном неизменном remote, а не чистый idle
без polling. Оно не моделирует сетевую latency, SSH/credential helpers,
нагрузку приложения, deploy/build, rollback, restart и память transient Git.
Sampling-процесс потребляет собственный CPU, который не входит в агентские
счётчики. Общее system contention не изолировано. Шесть polling-интервалов
и дискретность jiffies недостаточны для приёмки 10-минутного CPU-бюджета.
Следующий обязательный замер — 600s на том же fixture, затем отдельно
managed-дерево с агентом + nginx master/worker и отдельным учётом приложения.
