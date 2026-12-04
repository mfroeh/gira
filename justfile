# To be able to use trace points during recording without sudo needs the below once per boot
# `sudo sysctl kernel.perf_event_paranoid=-1 && sudo chmod -R a+rX /sys/kernel/tracing`
# Visualize syscalls using `perf trace -i perf.data -s`.
record-bench BENCHMARK *ARGS:
    perf record -e cycles,raw_syscalls:* -g -F 10000 just bench {{BENCHMARK}} {{ARGS}} --profile-time 5
    perf script report gecko

stat-bench BENCHMARK *ARGS:
    perf stat just bench {{BENCHMARK}} {{ARGS}} --profile-time 5

# Visualize by first finding $PID using `perf sched timehist`, and then `perf sched timehist --state --pid $PID`.
record-sched-bench BENCHMARK *ARGS:
    perf sched record -g just bench {{BENCHMARK}} {{ARGS}} --profile-time 5

bench BENCHMARK *ARGS:
    cargo bench --bench {{BENCHMARK}} -- {{ARGS}}
