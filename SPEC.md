# memgate — Mac 重ジョブのメモリ・アドミッション制御

## 目的

Mac Studio (64GB) で重いジョブ（学習・3D生成・LLMサーバ等）が重なると、合計フットプリントが膨らみスワップが飽和する。運用ルール「重ジョブの合計フットプリント目安 50GiB 以内」は紙のルールのままで、投入側で効かせる仕組みがなかった。本ツールはその仕組み化である。

## 置き場所

- 本体: `~/tools/memgate/memgate.py`（Python3 標準ライブラリのみ、単一ファイル）
- 設定: `~/tools/memgate/config.json`
- 状態: `~/tools/memgate/state/queue/`, `state/running/`, `state/done/`（各ジョブ1つの JSON）
- 台帳: `~/tools/memgate/ledger.jsonl`（1行1イベント、追記のみ）
- ログ: `~/tools/memgate/logs/<job-id>.log`
- 警告: `~/tools/memgate/alerts.log`
- launchd: `~/Library/LaunchAgents/com.example.memgate.plist`（30秒間隔で tick）
- 手順書: `~/tools/memgate/README.md`

## 計測の定義

- ページサイズは `vm_stat` のヘッダから取得（この Mac は 16384 bytes）。
- `system_gib` = (Pages active + Pages wired down + Pages occupied by compressor) × ページサイズ。inactive / speculative / free は回収可能キャッシュとして数えない。
- `tracked_gib` = memgate 管理下で実行中の全ジョブについて、プロセスツリー RSS 合計（`ps -Ao pid,ppid,rss` のスナップショットから子孫を辿って合算）。
- 個別ジョブのツリー RSS も同じ方法で測る。

## 設定（config.json の既定値、環境変数で上書き可）

- `budget_gib`: 50（管理下ジョブ合計の上限。環境変数 `MEMGATE_BUDGET_GIB`）
- `ceiling_gib`: 60（システム全体の上限。`MEMGATE_CEILING_GIB`）
- `runaway_gib`: 30（単一ジョブの異常膨張の警告閾値。`MEMGATE_RUNAWAY_GIB`）
- `est_blowout_factor`: 2.0、`est_blowout_slack_gib`: 4（実測が est×factor+slack を超えたら警告）

## CLI

- `memgate.py submit --name <名前> --est-gib <数値> [--cwd <dir>] [--force] -- <コマンド...>`
  - ジョブ JSON を作り、即座にアドミッション判定する。通過すれば起動、しなければ queue に残す。job id と ADMITTED / QUEUED を標準出力に出す。
  - est-gib が budget_gib を単体で超える場合は QUEUED にせずエラーで弾く（--force のときだけ通す）。
  - 環境変数 `MEMGATE_BYPASS=1` または `--force` でゲートを迂回する（ただし記録と台帳には残す。イベント種別に bypass を明記）。
- `memgate.py tick`（launchd から30秒毎）
  1. 終了したジョブを running から done へ移し、台帳に記録。
  2. queue の先頭から FIFO で、通過できるジョブを起動していく（先頭が通過できない場合はそこで止める厳密 FIFO）。
  3. 実行中ジョブのツリー RSS を測り、異常膨張を検知したら警告（後述）。
- `memgate.py status` — system_gib / tracked_gib、実行中（名前・est・実測RSS・経過時間）と待機中の一覧を表示。
- `memgate.py cancel <job-id>` — 待機中は除去、実行中はプロセスグループへ SIGTERM。
- `memgate.py config` — 有効な設定値を表示。

## アドミッション判定

次を両方満たすときだけ起動する:
1. `tracked_gib + est_gib <= budget_gib`
2. `system_gib + est_gib <= ceiling_gib`

## 起動方法

- ジョブは `memgate.py _run <job-id>` というラッパ経由で起動する。ラッパが実コマンドを子プロセスとして実行し、終了コードを `state/running/<job-id>.exit` に書く。tick はこのファイル（またはラッパの消滅）で終了を検知する。
- ラッパは `subprocess.Popen(..., start_new_session=True)` でセッションを切り、標準出力・標準エラーは `logs/<job-id>.log` に追記する。SSH や tmux が切れてもジョブは死なない。
- 状態変更は fcntl ロック（`~/tools/memgate/state/.lock`）で直列化する。

## 異常膨張の検知と通知（殺さない、知らせるだけ）

tick のたびに実行中ジョブのツリー RSS を測り、次のどちらかで警告する:
- ツリー RSS が `runaway_gib` 超え
- ツリー RSS が `est × est_blowout_factor + est_blowout_slack_gib` 超え

警告の通知先（全部 best effort、失敗しても tick は続行）:
1. `alerts.log` に1行追記（同一ジョブ・同一種別は10分に1回まで）
2. 台帳に `alert` イベント
3. `alert hook script () system NOTE memgate "<内容>"` を呼ぶ（存在する場合のみ）

## 台帳イベント

`submit`, `admit`, `queue`, `start`, `exit`（終了コード付き）, `alert`, `cancel`, `bypass` を、時刻・job id・名前・est・判定時の tracked_gib / system_gib とともに JSON で1行ずつ記録する。

## launchd

`com.example.memgate.plist`: ProgramArguments は `/usr/bin/python3 /path/to/memgate/memgate.py tick`、StartInterval 30、RunAtLoad true、標準出力・エラーは `~/tools/memgate/logs/tick.log`。README に load / unload / 完全停止の手順を書く。

## README に含めること

使い方（submit / status / cancel / bypass）、設定値の意味、launchd の有効化・停止・復旧手順、台帳とログの場所、既存の投入経路（手動起動や他の常駐物）とは独立で、それらを止めたり妨げたりしないことの明記。

## 禁止事項

- 既存の無関係なプロセスを殺す・止める・変更するコードを書かない。memgate が管理するのは自分が起動したジョブだけ。
- 外部ネットワークアクセス、課金 API、GLM は使わない。
- Python 標準ライブラリ以外に依存しない。
