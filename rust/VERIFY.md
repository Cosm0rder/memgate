# memgate Rust ポート 互換検証メモ

正本 `~/tools/memgate/memgate.py`（および `SPEC.md` / `README.md` / `config.json` / `tests/hog*.py`）に対する Rust 実装（`~/tools/memgate-rs/target/release/memgate`）の互換検証結果と既知の差分一覧。

すべての検証は `~/tools/memgate-rs/scratch/` 配下の隔離環境（コピーした `memgate.py` / `config.json` と隔離 `HOME`＋ダミー `アラートフックスクリプト`）で実施し、本番 `~/tools/memgate/`・本番 LaunchAgent・本番 `アラートフックスクリプト`・本番 oMLX には一切触れていない。

---

## 1. CLI・終了コード・出力形式の比較結果

`scratch/verify_all.py` により、Python 版と Rust 版を同一入力で並列検証した結果：

| 検証項目 | Python 終了コード | Rust 終了コード | 結果 | 備考・差分 |
| --- | ---: | ---: | --- | --- |
| `config`（`config.json` 読み込み） | 0 | 0 | **完全一致** | JSON キー順・値・インデントまでバイト一致 |
| `config`（`MEMGATE_BUDGET_GIB` 等環境変数上書き） | 0 | 0 | **完全一致** | バイト一致 |
| `config`（不正 float 環境変数） | 1 | 1 | **動作一致** | stderr 形式に軽微差分（後述 §3） |
| `status`（アイドル、人間向け） | 0 | 0 | **形式一致** | `system_gib` のみ計測時刻差による微差（±0.03 GiB） |
| `status --json`（アイドル） | 0 | 0 | **形式一致** | キー順・型・小数丸め桁一致（`ts`, `system_gib`, `ceiling_gib`, `tracked_gib`, `budget_gib`, `running`, `queued`） |
| `status --json`（実行中ジョブあり） | 0 | 0 | **形式一致** | `running[]` キー順一致（`job_id`, `name`, `est_gib`, `rss_gib`, `elapsed_sec`, `wrapper_pid`, `pgid`, `bypass`） |
| `tick`（アイドル） | 0 | 0 | **完全一致** | stdout/stderr ともに空 |
| サブコマンドなし / 不明サブコマンド | 2 | 2 | **終了コード一致** | stderr の `prog` 名等に軽微差分（後述 §3） |
| `submit` 必須引数不足 | 2 | 2 | **終了コード一致** | stderr の改行位置等に軽微差分（後述 §3） |
| `submit --est-gib -1` | 2 | 2 | **完全一致** | stderr バイト一致 |
| `submit` `--` 後コマンド空 | 2 | 2 | **完全一致** | stderr バイト一致 |
| `submit --cwd /nonexistent_dir_xyz` | 2 | 2 | **完全一致** | stderr バイト一致 |
| `submit --est-gib 55`（`budget_gib` 超過） | 1 | 1 | **完全一致** | stderr バイト一致 |
| `submit` 正常投入（`ADMITTED`） | 0 | 0 | **形式一致** | `<YYYYMMDD-HHMMSS-UUUUUU-RRRR-slug> ADMITTED` |
| `tick` による終了回収（`state/running` → `state/done`） | 0 | 0 | **完全一致** | done JSON の全 19 キー順一致、`exit_code: 0` |
| `ledger.jsonl` の 1 行 JSON 形式・イベント列 | — | — | **形式一致** | `submit`→`admit`→`start`→`exit` の順序・キー順・Python 風セパレータ（`", "` / `": "`）一致 |
| 厳密 FIFO 待機（先頭が詰まると後続の小さいジョブも待機） | 0 | 0 | **PASS** | `q-big`（10 GiB）の後ろの `q-small`（0.1 GiB）は追い越さない |
| `cancel` 待機中ジョブ | 0 | 0 | **完全一致** | `<job-id> CANCELLED (removed from queue)`、次回 `tick` で後続起動 |
| `cancel` 実行中ジョブ（`SIGTERM` to `pgid`） | 0 | 0 | **完全一致** | `<job-id> CANCELLED (sent SIGTERM to pgid <pgid>)`、`tick` 回収時 `status="cancelled"`, `exit_code=-15` |
| `cancel` 完了済みジョブ | 1 | 1 | **完全一致** | `Error: job <job-id> has already finished.` |
| `cancel` 不存在ジョブ | 1 | 1 | **完全一致** | `Error: job not found: <job-id>` |
| バイパス（`--force` / `MEMGATE_BYPASS=1`） | 0 | 0 | **完全一致** | `bypass: true`, `bypass_reason`, `ledger.jsonl` の `bypass` イベント、`status` の `[bypass]` 表示 |
| Python ↔ Rust 状態相互運用 | 0 | 0 | **PASS** | Python で `submit`（`QUEUED`）→ Rust で `status`/`tick`（起動）→ Python で `tick`（回収）が正常完了 |
| `flock` 排他ロック（`state/.lock`） | 0 | 0 | **PASS** | Python 側で `LOCK_EX` を 0.4s 保持中、Rust `tick` が解放まで待機（0.412s） |
| ラッパ消滅回収（`wrapper_gone`） | 0 | 0 | **PASS** | 死んだ `wrapper_pid`＋`.exit` なしを `tick` で `wrapper_gone: true`, `exit_code: null` として回収 |

---

## 2. メモリ計測（`phys_footprint` / `system_gib`）と `hog` 検証結果

### 計測方式の比較

- **Python 版**:
  - `system_gib`: `/usr/bin/vm_stat` をパースし `(Pages active + Pages wired down + Pages occupied by compressor) × page_size / 1024^3`。
  - プロセスツリーメモリ: `/bin/ps -Ao pid,ppid,rss` で親子関係を取得し、`/usr/bin/top -l 1 -n 5000 -stats pid,mem` の `MEM`（`phys_footprint`、整数 `M`/`K`/`G` 丸め）を合算（失敗時 `ps` RSS フォールバック）。
- **Rust 版**:
  - `system_gib`: Mach `host_statistics64(mach_host_self(), HOST_VM_INFO64, ...)` の `active_count + wire_count + compressor_page_count` × `host_page_size`（失敗時 `/usr/bin/vm_stat` フォールバック）。
  - プロセスツリーメモリ: `libproc` の `proc_listpids(PROC_PPID_ONLY, ppid, ...)` で子孫 PID を辿り、`proc_pid_rusage(pid, RUSAGE_INFO_V2, ...)` の `ri_phys_footprint`（バイト単位の生値、圧縮ページ込み）を合算（失敗時は `proc_pidinfo(PROC_PIDTASKINFO)` → `/bin/ps -o rss=` へフォールバック）。

### 同一実行中プロセスに対する実測値の比較（`hog_active.py` / `hog.py`）

`~/tools/memgate/tests/hog_active.py` と `~/tools/memgate/tests/hog.py` を隔離環境で起動し、**同一の実行中プロセス**に対して Rust 版と Python 版の `status --json` を連続実行して比較した：

| テストジョブ | 確保メモリ | Rust `rss_gib` (`proc_pid_rusage`) | Python `rss_gib` (`top` MEM) | 差分 (Rust − Python) |
| --- | ---: | ---: | ---: | ---: |
| `hog_active.py 1500 10`（常時書き込み） | 1500 MiB (1.4648 GiB) | **1.4748 GiB** | **1.4749 GiB** | **-0.0001 GiB**（約 0.1 MiB） |
| `hog.py 1024 6`（確保後 sleep） | 1024 MiB (1.0000 GiB) | **1.0067 GiB** | **1.0072 GiB** | **-0.0005 GiB**（約 0.5 MiB） |
| `system_gib`（アイドル同時計測） | — | **34.8386 GiB** | **34.8651 GiB** | **-0.0265 GiB**（計測時刻差） |

- **結論**: `ri_phys_footprint` は macOS `top` の `MEM` 列と同一のカーネルカウンタであるため乖離は極めて小さく（0.0005 GiB 以内、`top` の 1 MiB 単位丸めに起因する端数差のみ）、`hog.py` のような圧縮対象になり得るメモリも含め正確に捕捉できる。

### 異常膨張アラート検証（`hog_active.py 1500 10`）

`MEMGATE_RUNAWAY_GIB=1.0`, `MEMGATE_EST_BLOWOUT_FACTOR=2.0`, `MEMGATE_EST_BLOWOUT_SLACK_GIB=0.5`, `--est-gib 0.2`（`est_blowout` 閾値 `0.90 GiB`、`runaway` 閾値 `1.00 GiB`）で投入し、`tick` を 2 回連続実行：

1. 1 回目の `tick` で `alerts.log` に `[runaway]` と `[est_blowout]` の 2 行が追記された。
2. `ledger.jsonl` に `event: "alert"` が 2 件記録された。
3. 隔離 `HOME/アラートフックスクリプト` が `system NOTE memgate "<内容>"` 引数で 2 回呼ばれた。
4. 直後の 2 回目の `tick` では 10 分クールダウン（600 秒）により重複通知が抑制され、追記件数は増えなかった。
5. `memgate` は `hog_active.py` を強制終了せず（仕様通り通知のみ）、ジョブは 10 秒後に `active hog done` をログへ出力して `exit_code: 0` で正常終了し、次回 `tick` で `state/done/` へ回収された。

---

## 3. Python 版との差分一覧（把握済み・意図的差分）

| # | 項目 | Python 版 | Rust 版 | 影響・位置づけ |
| --- | --- | --- | --- | --- |
| 1 | CLI usage/error のプログラム名 | `memgate.py` | `memgate` | バイナリ名に合わせた自然な変更。終了コード（2）は一致。 |
| 2 | ルート usage の選択肢表示 | `{submit,tick,status,cancel,config,_run}`（Python `argparse` の仕様で `SUPPRESS` でも choices に `_run` が出る） | `{submit,tick,status,cancel,config}`（`_run` はヘルプ上非表示、実行は可能） | 運用上問題なし（`_run` は内部ラッパ専用）。 |
| 3 | 環境変数の不正 float 時の stderr | Python の未捕捉 `ValueError` Traceback 全体（exit 1） | `Error: Invalid float for MEMGATE_...` の 1 行（exit 1） | 終了コード（1）一致、視認性向上。 |
| 4 | `phys_footprint` の分解能 | `top` 出力由来の 1 MiB / 1 KiB 丸め | `proc_pid_rusage` 由来のバイト精度（小数 4 桁 GiB 丸め） | 差は ≤ 0.0005 GiB。むしろ精度向上。 |
| 5 | ベースディレクトリ上書き環境変数 | なし（常に `Path(__file__).resolve().parent`） | 未設定時は `current_exe().canonicalize().parent()` で完全同一。任意で `MEMGATE_BASE_DIR` 指定時のみ上書き可 | 本番互換を維持しつつ、単一バイナリの隔離テスト・別ディレクトリ運用を容易化。 |
| 6 | `--help` 時のディレクトリ作成 | `main()` 冒頭で `ensure_dirs()` が走るため `--help` でも `state/` 等を作成 | ヘルプ表示のみではディレクトリを作らず、実コマンド実行時に `ensure_dirs()` を実行 | ビルド出力ディレクトリ等を汚さない安全側改善。 |
