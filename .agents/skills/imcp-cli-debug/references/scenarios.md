# IMCP-CLI再現シナリオ

以下は、リポジトリルートでPowerShellから`imcp-cli`を実行する例である。先に`cargo build --locked --manifest-path utils/Cargo.toml -p imcp-cli`を実行し、現行ソースから生成した実行ファイルを使う。Cargo経由で個別に実行する場合は`cargo run --locked --manifest-path utils/Cargo.toml -p imcp-cli -- <subcommand> ...`を使う。

## 既知のフレームを作る

全フレームはu32の`seq`を持つ。ACKは`ackedSeq`、Pongは`pingSeq`で対象フレームのSeqを指定する。`pack --seq`は直接encodeするときのヘッダーSeqであり、`master`へ渡したフレームは送信時に採番し直される。

```powershell
$cli = if ($env:OS -eq 'Windows_NT') { '.\utils\target\debug\imcp-cli.exe' } else { './utils/target/debug/imcp-cli' }

# client(0x00)からmaster(0x01)へのJOIN
& $cli pack --from 0x00 --to 0x01 --packet-type join --id 0xCAFEBABE --seq 0
# client(0x02)からmaster(0x01)へのPING
& $cli pack --from 0x02 --to 0x01 --packet-type ping --seq 0
# client(0x02)からmaster(0x01)へのACK（ackedSeqは受信フレームのseq）
& $cli pack --from 0x02 --to 0x01 --packet-type ack --acked-seq 0 --seq 1
# client(0x02)からmaster(0x01)へのSET
& $cli pack --from 0x02 --to 0x01 --packet-type set --data FE00 --seq 2
# master(0x01)からclient(0x02)へのReleaseAddress
& $cli pack --from 0x01 --to 0x02 --packet-type release-address --address 0x02 --seq 3
```

作ったhexは、送信前に次で確認する。

```powershell
& $cli unpack --format json --data FE010003000000000400BEBAFDDECA36FF
```

`unpack`のJSONには`seq`、ACKの`ackedSeq`、Pongの`pingSeq`が表示される。

## JOIN成功シーケンス

stdinはワイヤ上のhexを1行ずつ受け取る。JOIN後にclient ACKを遅延して渡すと、ACK到着後に再送が止まる。新規masterの最初のSetAddressは`seq=0`なので、次のACKは`ackedSeq=0`である。masterが既に他のframeを送っている場合は、`tx`フレームの`seq`を読み、その値を`--acked-seq`に指定してACKを作る。

```powershell
$join = 'FE010003000000000400BEBAFDDECA36FF'
$ack = 'FE0102020100000004000000000004FF'

& { Write-Output $join; Start-Sleep -Milliseconds 100; Write-Output $ack } |
  & $cli master --stdin --format json
```

期待する観測:

- `rx frame_type=join`
- `tx event=bytes`のSetAddress（`seq=0`）が1件
- `rx frame_type=ack`の`ackedSeq=0`
- ACK後にSetAddressが追加出力されない

## ACK紛失と再送

ACKを渡さずEOFにすると、SetAddressは初回を含めて3回出力され、その後stdinモードが終了する。

```powershell
$join = 'FE010003000000000400BEBAFDDECA36FF'
@($join) | & $cli master --stdin --format json
```

serialモードではプロセスは終了せず、同じ再送上限後にそのassignmentを破棄して受信待ちへ戻る。破棄したアドレスは再利用しないため、次のJoinには次のアドレスが割り当てられる。再送周期や上限を変更した場合は、期待値を実装の定数に合わせる。

## ReleaseAddressとアドレス再利用

ReleaseAddressはmasterが使用中と認識しているunicastアドレスにだけ送る。実機接続中は`--control-stdin`の`release`コマンドが利用できる。

```powershell
& $cli master --port COM3 --format json --control-stdin
release 0x02
```

clientがReleaseAddressをACKすると、masterはそのアドレスをfreeに戻す。次のJoinには同じアドレスが再利用され得る。ACKが返らない場合、clientは`NotReady`、masterはアドレスをreservedのまま保持する。これは安全側の仕様であり、lease/TTLによる自動回収はない。

## PINGとSETの応答

master自身のアドレスは`0x01`なので、masterが応答する入力はmaster宛てにする。

```powershell
$ping = & $cli pack --from 0x02 --to 0x01 --packet-type ping --seq 0
$set = & $cli pack --from 0x02 --to 0x01 --packet-type set --data FE00 --seq 2

@($ping) | & $cli master --stdin --format json
@($set) | & $cli master --stdin --format json
```

PINGにはmaster(0x01)からclient(0x02)へのPongが出る。Pongの`pingSeq`は受信したPingの`seq`である。SETにはmasterからclientへのACKが出て、`ackedSeq`は受信したSetの`seq`である。master宛てでないPINGは受信フレームとして表示されるだけで、応答しない。

## 分割入力と破損復帰

パーサーはstdinの行を単なるchunkとして扱うため、1フレームを複数行に分けても再構成できる。

```powershell
& { Write-Output 'FE010003000000000400BEBA'; Start-Sleep -Milliseconds 50; Write-Output 'FDDECA36FF' } |
  & $cli master --stdin --format json
```

チェックサムを壊したフレームの後に有効なPINGを渡し、errorの後にPONGが出ることを確認する。

```powershell
$badJoin = 'FE010003000000000400BEBAFDDECA37FF'
$ping = & $cli pack --from 0x02 --to 0x01 --packet-type ping --seq 0
& { Write-Output $badJoin; Write-Output $ping } |
  & $cli master --stdin --format json
```

## masterからの発信

起動時の発信は`--send`を繰り返し指定する。masterからunicast Pingを送った場合はPong待ちとしてLRUに登録され、250ms間隔で最大3回送信する。応答がなければ保留を破棄する。

```powershell
$ping = 'FE02010000000000000003FF'
@() | & $cli master --stdin --format json --send $ping
```

masterからSetやSetAddressを送った場合も同様にLRUで管理する。LRUが満杯の場合は最も古い保留をevictionする。ACK待ち中にclientからSetが届いても、そのSetへのACKは待たずに送る。

実機接続中の発信は次の形で行う。ポート名は`watch --list --format json`の結果から選び、ユーザーの依頼なしに送信しない。

```powershell
& $cli master --port COM3 --format json --control-stdin
send FE02010000000000000003FF
release 0x02
```

## DATAとスタッフィング

DATAはmasterの自動応答対象ではない。予約バイトを含むpayloadを`pack`し、`unpack`でワイヤ上のESC処理と復元payloadを確認する。

```powershell
$data = & $cli pack --from 0x01 --to 0x02 --packet-type data --data FEFDFD00 --seq 0
& $cli unpack --format json --data $data
```

## 最小の診断記録

報告には次を残す。

- 実行モード（`watch`、`master --stdin`、`master --port`）とCLI引数
- 入力フレームの生成コマンドまたはhex
- `rx`/`tx`のJSON Linesと、再送回数・`seq`・`ackedSeq`/`pingSeq`
- 実機ポート、baud、実機送信の有無
- `cargo test`、clippy、rustfmtの結果（コード変更時）
