# Falcon BMS 接続

Manager の Falcon BMS 対応は、Falcon BMS 4.38（Windows、F-16C Block 50/52 の MFD）を対象にしています。DCS-BIOS のような export/import プロトコルは BMS に存在しないため、出力は Windows 共有メモリの読み取り、入力は `falcon-bms-callbacker` への UDP 送信で行います。

## データ経路

```text
Falcon BMS 4.38 (同じ Windows PC)
  -> FalconSharedMemoryArea / FalconSharedMemoryArea2
     / FalconSharedMemoryAreaString / FalconSharedOsbMemoryArea
  -> Manager: 50 ms 間隔の read-only ポーリング
  -> Manager status (接続状態・AcName・ライトビット・OSB ラベル)
  -> Adapter output mapping -> Role 出力デバイス (OSB ラベル 8 byte 文字列)

Button / switch
  -> Pico GPIO/matrix scan -> HCP ControlEvent -> IMCP -> Manager mapping
  -> Falcon BMS adapter: UDP callback 名 (例: "SimCBEOSB_1L\n")
  -> falcon-bms-callbacker (既定 UDP 9027)
  -> アクティブな BMS keyfile のキー割り当て
  -> Falcon BMS cockpit
```

## 前提

- Falcon BMS 4.38 と Manager が同じ Windows PC で動いていること。
  共有メモリは Windows のローカル Named Section であり、別 PC からは読めません。
  `RTTRemote` のミラー共有メモリ経由は未対応です。
- 入力を使う場合は、BMS PC 上で [`falcon-bms-callbacker`](https://github.com/kungfoo/falcon-bms-callbacker) を起動していること。
  既定では UDP 9027 を待ち受け、BMS のアクティブな keyfile を監視します。
- 使用中の keyfile に `SimCBEOSB_1L`〜`SimCBEOSB_20L`、`SimCBEOSB_1R`〜`SimCBEOSB_20R` のキー割り当てがあること。
  callbacker は keyfile に存在しない callback を実行しません。
- Manager は共有メモリを読み取り専用で参照し、BMS の設定ファイルやプロセスを変更しません。

## セットアップ

1. BMS を起動し、F-16C のミッションに入って 3D cockpit を表示します。
2. `falcon-bms-callbacker` を起動します（既定 `config.toml`: `listen_address = "0.0.0.0"`, `listen_port = 9027`）。
3. Manager の「ソフトウェア接続」で **Falcon BMS** を選びます。
   - 送信ホスト / ポート（既定 `127.0.0.1:9027`）を確認して「保存して開始」。
   - 共有メモリを読めるようになると接続状態が `connecting` から `receiving` になります。
   - 機体名（共有メモリ `FalconSharedMemoryAreaString` の `AcName`）、`vehicleACD`、BMS バージョン、飛行状態、`LightBits`/`LightBits2`/`LightBits3` とアクティブなビットが表示されます。
4. 「Adapter設定」で対象 Adapter に **Falcon BMS** を選びます。
   - `AcName` が F-16 系（例: `F-16C-50`、`F-16C Block 50`）なら、内蔵プロファイル `F-16C_50`（`F-16C Block 50 MFD (BMS)`）が自動で照合されます。
   - 40 個の OSB（左 20、右 20）は `SimCBEOSB_1L`〜`SimCBEOSB_20R` に自動マッピングされます。
   - Role の Button 1〜20 は DDI の物理配置（左列下→上、上辺左→右、右列上→下、下辺右→左。F/A-18C の PB 1〜20 と同じ順）に対応します。BMS の OSB 番号は左上から時計回りなので、Button 1〜5 → OSB 16〜20、Button 6〜10 → OSB 1〜5、Button 11〜15 → OSB 6〜10、Button 16〜20 → OSB 11〜15 に変換されます。
   - OSB ラベルを出力デバイスへ送る場合は、各 logical control の Output 側で
     `SimCBEOSB_*_line1` / `line2`（8 byte UTF-8）を選んで保存します。
5. 「マッピング」または実機ボタンで Role Input を発火して動作を確認します。

## 検証手順

読み取りだけで確認できる範囲から始めます。

1. Manager の状態が `receiving` になり、読み取り回数が増えることを確認します。
2. BMS のライト（Master Caution など）や機体を変えて、UI のアクティブビット・`LightBits*`・機体名が変わることを確認します。
3. `falcon-bms-callbacker` のログに送信した callback 名（例: `Received CallbackReceived { callback: "SimCBEOSB_1L" }`）が出ることを確認します。
4. 実機ボタンを押し、Manager のログ → callbacker のログ → BMS cockpit の順に変化を確認します。
   UDP 送信成功や callbacker への到達だけでは、BMS 側の cockpit 状態が変わったことの証明にはなりません。

このリポジトリの自動テストは、Falcon BMS 共有メモリのバイナリ配置（FlightData v118 / FlightData2 v22 系の固定 prefix）、文字列エリア、OSB 仮想アドレス、callback 名検証、UDP 送信、プロファイル照合を fake データで検証します。実機の BMS 4.38 に対する live 検証は、BMS を起動した Windows PC 上で上記手順を実施して記録してください。

## 制限事項

- MFD の画面テクスチャ（RTT Remote）は読みません。共有メモリから取得できるのはライトビット、`AcName` などの文字列、OSB ラベル文字列（`FalconSharedOsbMemoryArea`）までです。
- 共有メモリの読み取りは Windows のみです。Linux では接続状態が `error` になり、診断に「Windows のみ」と表示されます。
- `falcon-bms-callbacker` は callback 呼び出し時に BMS ウィンドウをフォアグラウンドへ切り替えてキー入力します。
  Manager 側でフォーカスやキー競合を管理しないため、BMS 以外のウィンドウ操作中は動作しない場合があります。
- 同じ PC で DCS と BMS を同時に接続していると、両方の Adapter が同じ F-16 系機体に自動マッピングされ得ます。
  使わない側の接続は停止してください。
- 共有メモリの構造体レイアウトは BMS 4.38 の `Tools/SharedMem/FlightData.h`（FlightData v118、FlightData2 v22/v23）を基準にしています。
  それ以前の BMS や将来のバージョンでは未検証です。
