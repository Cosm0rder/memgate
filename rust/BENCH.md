# memgate ベンチマーク比較（Python 版 vs Rust 版）

`~/tools/memgate/memgate.py`（正本コピー）と `~/tools/memgate-rs/target/release/memgate` を、同一の隔離ディレクトリ・同一の `config.json`・同一環境変数（`MEMGATE_CEILING_GIB=200`、隔離 `HOME`）のもとで比較した実測結果。

## 計測環境

- **OS**: macOS 27.2 (Build 26B118)
- **CPU**: Apple M5 Max
- **Python**: `/usr/bin/python3` (Python 3.9.6)
- **Rust**: `rustc 1.100.1 (20ddd0171 2026-11-25)` / `cargo build --release`（`opt-level = 3`, `lto = true`, `codegen-units = 1`, `strip = true`）
- **配置サイズ**: Python スクリプト `37,471 bytes`（36.6 KiB、実行には `/usr/bin/python3` ランタイムが必要） / Rust 単一バイナリ `620,256 bytes`（605.7 KiB）
- **計測スクリプト**: `scratch/bench.py`（ウォームアップ 2 回後、時間計測は各 10 回・中央値、最大 RSS は `/usr/bin/time -l` の `maximum resident set size` 各 5 回・中央値）

---

## (a) `tick` 実行時間（各 10 回、中央値）

| 条件 | Python 版（中央値） | Python 版（min–max） | Rust 版（中央値） | Rust 版（min–max） | 高速化倍率 |
| --- | ---: | ---: | ---: | ---: | ---: |
| `tick`（アイドル：実行中 0 件・待機 0 件） | **441.76 ms** | 439.95–467.30 ms | **2.45 ms** | 2.24–2.76 ms | **180.2×** |
| `tick`（アクティブ：実行中 1 件 `/bin/sleep 60`） | **846.95 ms** | 842.13–905.14 ms | **2.56 ms** | 2.40–2.66 ms | **330.3×** |
| （参考）`status --json`（アイドル） | **439.30 ms** | 436.36–453.95 ms | **2.56 ms** | 2.28–2.69 ms | **171.9×** |
| （参考）`status --json`（実行中 1 件） | **446.30 ms** | 443.37–449.42 ms | **2.66 ms** | 2.32–2.87 ms | **167.7×** |

### 高速化の要因

- **Python 版**: `vm_stat` / `ps -Ao pid,ppid,rss` / `top -l 1 -n 5000 -stats pid,mem` をサブプロセスとして毎回起動する。特に `top -l 1 -n 5000` が 1 回あたり約 400 ms を要し、アクティブ時の `tick` では FIFO 判定用とアラート検査用の 2 回呼ばれるため約 850 ms かかる。
- **Rust 版**: サブプロセスを一切起動せず、macOS ネイティブ API を直接呼ぶ。
  - システム全体メモリ: Mach `host_statistics64(HOST_VM_INFO64)` + `host_page_size`
  - プロセスツリー列挙: `libproc` `proc_listpids(PROC_PPID_ONLY, ppid, ...)`（実行中ジョブ配下のみ探索）
  - プロセス物理フットプリント: `proc_pid_rusage(pid, RUSAGE_INFO_V2)` の `ri_phys_footprint`

---

## (b) 最大 RSS（`/usr/bin/time -l` `maximum resident set size`、各 5 回中央値）

| 計測対象 | Python 版（中央値 / 最大） | Rust 版（中央値 / 最大） | 削減比 |
| --- | ---: | ---: | ---: |
| 起動のみ（`--help`） | **17.23 MiB**（17.25 MiB） | **1.98 MiB**（1.98 MiB） | **8.7× 削減** |
| `tick`（アイドル） | **17.45 MiB**（17.53 MiB） | **2.27 MiB**（2.27 MiB） | **7.7× 削減** |
| `tick`（実行中 1 件） | **17.56 MiB**（17.61 MiB） | **2.30 MiB**（2.31 MiB） | **7.6× 削減** |

> 注: Python 版は `tick` 実行中に別プロセスとして `vm_stat` / `ps` / `top` も一時的に生成されるため、システム全体の瞬間フットプリント差はさらに大きい（上記は親プロセス自体の最大 RSS）。

---

## (c) 起動のみの時間（各 10 回、中央値）

| コマンド | Python 版（中央値） | Python 版（min–max） | Rust 版（中央値） | Rust 版（min–max） | 高速化倍率 |
| --- | ---: | ---: | ---: | ---: | ---: |
| `--help` | **31.87 ms** | 31.62–32.37 ms | **2.34 ms** | 2.09–2.50 ms | **13.6×** |
| `config`（`config.json` 読み込み＋JSON 出力） | **31.30 ms** | 30.69–31.48 ms | **2.33 ms** | 2.04–2.44 ms | **13.4×** |

---

## 備考

- 30 秒間隔の `launchd` `tick` におけるオーバーヘッドは、Python 版の約 440–850 ms / 17.5 MiB から、Rust 版では約 2.5 ms / 2.3 MiB へと大幅に低減される。
- `cargo build --release` の依存クレートは `libc`、`serde`、`serde_json`（`preserve_order` 有効）の 3 クレートのみ。
