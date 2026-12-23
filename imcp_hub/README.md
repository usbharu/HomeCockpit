# IMCP Hub

IMCP Hub の回路設計と関連資料です。物理層の共通条件は [`../docs/imcp-physical-layer.md`](../docs/imcp-physical-layer.md) を正本とします。

## 構成

| 対象 | リポジトリ内の場所 | 備考 |
| --- | --- | --- |
| Hub メイン基板回路図・PCB | [`pcb/main_board/`](pcb/main_board/) | 8child並列コネクタ付き。ユニバーサル基板95×72mm Bタイプをフル使用 |
| 物理層仕様 | [`../docs/imcp-physical-layer.md`](../docs/imcp-physical-layer.md) | 2線半二重RS-485マルチドロップの共通仕様 |

回路図: [`pcb/main_board/imcp_hub_main_board.kicad_sch`](pcb/main_board/imcp_hub_main_board.kicad_sch)

PCB: [`pcb/main_board/imcp_hub_main_board.kicad_pcb`](pcb/main_board/imcp_hub_main_board.kicad_pcb)

KiCad 10 の `.kicad_sch` を正本として直接編集する。生成スクリプトは使用しない。

## 部品選定方針

すべての部品は **秋月電子通商で現在安定して入手できることを基準**に選定する。下表の販売コードと在庫状況は 2026-12-22 時点で秋月通販サイトを確認したもの。在庫数は変動するため、発注時に再確認する。

- 半導体・コネクタ・保護部品は秋月の在庫品を採用する。
- 以前候補にした TPS63000、SM712、TPS63000用インダクタ・外付けコンデンサ・帰還抵抗は秋月での安定入手を確認できなかったため採用しない。
- 電源は秋月で入手可能な M78AR05-1（5V 1A、SIP3、内蔵インダクタ・コンデンサ）へ置き換えた。
- TVS は秋月で入手可能な P4KE シリーズ（DO-41）へ置き換えた。
- 抵抗・コンデンサ・PTC は秋月で入手可能な THT品または1608チップ品を採用する。

## 現時点の設計

- 上流: Raspberry Pi Pico（SC0915、RP2040、秋月 116132）のオンボードUSB（USB CDC）
- 下流: 2線半二重RS-485マルチドロップバス + +5V/1A給電、J1〜J8の8個のchildコネクタ（並列タップ）
- 8個のchildは1本のRS-485バスと合計+5V/1Aを共有する
- 通信速度: 115200 baud
- トランスシーバ: MAX3485ED（U1、秋月 116211）1個。ユニバーサル基板実装用にSOP8→DIP8変換基板（秋月 105154）へ実装しDIP8ソケットへ挿す
- Hubロジック（Pico/MAX3485）はPicoのUSB VBUSで給電する
- 下流バス+5VはJ9の外部12V入力からM78AR05-1（U2）で5V 1Aを生成して供給する
- J9入力: 6.5〜32V（12V/1Aアダプタ想定）。M78AR05-1は降圧型なので入力は6.5V以上必要

### ピン割り当て

| Picoピン | 機能 | 接続先 | ネット名 |
| --- | --- | --- | --- |
| GPIO0 (pin1) | UART0 TX | U1 DI (pin4) | `IMCP_TXD` |
| GPIO1 (pin2) | UART0 RX | U1 RO (pin1) | `IMCP_RXD` |
| GPIO2 (pin4) | DE制御 | U1 DE (pin3) + `/RE` (pin2)、R1 10kプルダウン | `IMCP_DE` |
| 3V3 (pin36) | 3.3V電源 | U1 VCC (pin8)、C1、R3、ADC_VREF (pin35) | `+3V3` |
| VBUS/VSYS (pin40/39) | 5V電源 | PicoモジュールUSB給電 | `+5V` |
| GND | 基準電位 | U1 GND (pin5)、D1〜D3、J1〜J8 pin3、F/R/C | `GND` |

未使用のPico GPIO・RUN・3V3_EN・AGNDは回路図上でno-connectとしている。

### 下流バスコネクタ

J1〜J8 は JST XH 1×04（`B4B-XH-A(LF)(SN)`、秋月 112249）8個。全コネクタの同じpinを並列接続し、1本のRS-485マルチドロップバスと+5V/1A（8child合計）を共有する。

| Pin | 信号 | 接続 |
| ---: | --- | --- |
| 1 | RS485_A | U1 A (pin6)、R2 pin1、R3 pin2、D1 pin1、D2 pin1 |
| 2 | RS485_B | U1 B (pin7)、R2 pin2、R4 pin1、D1 pin2、D3 pin1 |
| 3 | GND | U1 GND、D2 pin2、D3 pin2、R4 pin2 |
| 4 | +5V | F1 pin2（U2の5V出力からF1 1.6A PTC経由、8connectorで共有） |

### 専用電源入力

J9 は JST XH 1×02（`B2B-XH-A(LF)(SN)`、秋月 112247）。

| Pin | 信号 | 接続 |
| ---: | --- | --- |
| 1 | +12V IN | F2 pin1（12V/1Aアダプタ想定、6.5〜32V） |
| 2 | GND | 共通GND |

- U2: M78AR05-1（5V 1A DC-DCモジュール、SIP3、LM78xx互換pin配置、秋月 113536）
  - 内蔵: スイッチ・インダクタ・コンデンサ。外付けのインダクタ・帰還抵抗・出力コンデンサは不要
  - 出力電圧: 5V ±2%、最大出力電流: 1A、変換効率: 94%、リップル: 50mV（秋月掲載仕様）
- 入出力保護: F2 は入力用 1.1A PTC（MF-RX110、秋月 113585）、F1 は出力用 1.6A PTC（MF-RX160、秋月 113586）

### 終端・バイアス・保護

- R2: 120Ω終端（1/4W）。Hubをバス端として使用するとき実装する。
- R3/R4: 560Ωフェイルセーフバイアス（Aプルアップ、Bプルダウン）。バス上1か所（Hub側）に実装する。
- Hubを中間ノードにする場合はR2とバイアス抵抗を実装しない運用を文書で確認する。
- D1: P4KE6.8CA（双方向TVS、秋月 129631）をA-B間に接続
- D2/D3: P4KE15CA（双方向TVS、秋月 129635）をA-GND、B-GND間に接続
- C1: U1近傍の100nFデカップリング（リード型0.1µF 50V 2.54mm、秋月 104065）

## BOM（回路図から生成した現行値）

| Ref | Value | Footprint | 秋月販売コード | 備考 |
| --- | --- | --- | --- | --- |
| A1 | RaspberryPi_Pico | `Module:RaspberryPi_Pico_Common_THT` | 116132 | SC0915、在庫あり（2590個） |
| U1 | MAX3485ED | `Package_DIP:DIP-8_W7.62mm_Socket` | 116211 | SOP8→DIP8変換基板（秋月 105154）に実装、在庫あり |
| U2 | M78AR05-1 | `Package_SIP:SIP3_11.6x8.5mm` | 113536 | 5V 1A DC-DC、在庫あり（752個） |
| J1〜J8 | IMCP_BUS | `Connector_JST:JST_XH_B4B-XH-A_1x04_P2.50mm_Vertical` | 112249 | XH 4P×8個、在庫あり |
| J9 | PWR_12V_1A | `Connector_JST:JST_XH_B2B-XH-A_1x02_P2.50mm_Vertical` | 112247 | 電源入力XH 2P、在庫あり |
| F1 | 1.6A | `Library:Fuse_Bourns_MF-RX_Radial_P5.08mm` | 113586 | MF-RX160/72-0、在庫あり（3039個） |
| F2 | 1.1A | `Library:Fuse_Bourns_MF-RX_Radial_P5.08mm` | 113585 | MF-RX110/72-0、在庫あり（4342個） |
| D1 | P4KE6.8CA | `Diode_THT:D_DO-41_SOD81_P10.16mm_Horizontal` | 129631 | A-B間TVS、在庫あり（632パック） |
| D2 | P4KE15CA | `Diode_THT:D_DO-41_SOD81_P10.16mm_Horizontal` | 129635 | A-GND間TVS、在庫あり（685パック） |
| D3 | P4KE15CA | `Diode_THT:D_DO-41_SOD81_P10.16mm_Horizontal` | 129635 | B-GND間TVS、在庫あり（685パック） |
| R1 | 10k | `Resistor_THT:R_Axial_DIN0207_L6.3mm_D2.5mm_P10.16mm_Horizontal` | 108550 | 1/4W金属皮膜、在庫あり（476個） |
| R2 | 120 | `Resistor_THT:R_Axial_DIN0207_L6.3mm_D2.5mm_P10.16mm_Horizontal` | 125121 | 1/4Wカーボン、在庫あり（424個） |
| R3 | 560 | `Resistor_THT:R_Axial_DIN0207_L6.3mm_D2.5mm_P10.16mm_Horizontal` | 125561 | 1/4Wカーボン、在庫あり（517個） |
| R4 | 560 | `Resistor_THT:R_Axial_DIN0207_L6.3mm_D2.5mm_P10.16mm_Horizontal` | 125561 | 1/4Wカーボン、在庫あり（517個） |
| C1 | 100nF | `Capacitor_THT:C_Disc_D5.0mm_W2.5mm_P2.50mm` | 104065 | 0.1µF 50Vリード型、在庫あり（817個） |

組立時の追加部品: SOP8 1.27mm→DIP8変換基板（秋月 105154、在庫あり）をU1用に使用。

## 信号方向

| 信号 | 送信元 | 送信先 | 制御 |
| --- | --- | --- | --- |
| `IMCP_TXD` | A1 GPIO0 | U1 DI | 常時UART TX |
| `IMCP_RXD` | U1 RO | A1 GPIO1 | DE LOW時のみ有効 |
| `IMCP_DE` | A1 GPIO2 | U1 DE + `/RE` | 送信時HIGH、待機時LOW |
| `RS485_A/B` | U1 A/B ↔ J1〜J8 | 下流バス | DE HIGH時だけドライバがバスを駆動 |
| `IMCP_5V` | F1 pin2 | J1〜J8 pin4 | 下流バスへ+5V/1A給電（F1 1.6A PTC経由） |
| `PWR_IN_RAW` | J9 pin1 | F2 pin1 | 外部12V入力（6.5〜32V、12V/1A想定） |
| `PWR_IN` | F2 pin2 | U2 VI (pin1) | 保護済みレギュレータ入力 |
| `VREG_5V` | U2 VO (pin3) | F1 pin1 | M78AR05-1 5V 1A出力 |

## PCBレイアウト

- 基板: 95×72mm ユニバーサル基板 Bタイプ（秋月 103232相当、両面スルーホール2.54mm）を**フルサイズで使用**
- 寸法: 95×72mm。全部品を2.54mmグリッド上に配置し、スルーホール部品のみで構成する
- 配線: **片面基板の配線を前提に B.Cu（半田面）中心**で配線し、F.Cu（部品面）はジャンパーワイヤ用の**直線セグメントのみ**とする
  - B.Cu: 327セグメント（折れ曲がり配線可）
  - F.Cu: 12セグメント（すべて直線、両端はビア。曲がり配線なし）
  - F.Cuのジャンパーは**部品のコートヤード/本体領域を通過しない**（部品干渉を禁止した経路探索）
  - ビア24個（ジャンパワイヤの半田付け点に相当）、線幅0.7mm（電源・GND）/0.35mm（信号）
  - F.Cuのジャンパーは**部品のコートヤード/本体領域を通過しない**（部品干渉を禁止した経路探索）
- 配線コストを優先した配置:
  - 右端にJ1〜J8のXH 4Pコネクタを**同じ向きのまま縦1列**（7.62mmピッチ、y=7.62〜60.96）に配置
  - 各pin列が一直線に並ぶため、`RS485_A` / `RS485_B` / `GND` / `+5V` はそれぞれ**縦の直線1本**でJ1〜J8を接続する
  - 左にPico（A1）を配置し、USBポートを基板上端（コネクタ列と反対側）へ向けて開口を確保
  - 左中段にR1〜R4/D1〜D3を整列、中央上にU1（MAX3485EDのDIP8ソケット）とC1（x=68.58）、中央にU2 M78AR05-1、下段にF1/F2とJ9を配置
- 8個のchildコネクタはA/B/GND/+5Vを並列タップとして配線し、終端R2とバイアスR3/R4はHub側1か所のみ
- Pico非Wを使用するため、Pico footprint内のPico W用Antenna Copper Keep Outは削除している（`.kicad_pro` の `lib_footprint_mismatch` はこの差分のためignore）

## 検証

```sh
# 回路図 ERC（error と warning の両方を確認）
kicad-cli sch erc --severity-all \
  --output /tmp/imcp-hub-erc.rpt \
  imcp_hub/pcb/main_board/imcp_hub_main_board.kicad_sch

# CI と同じ error-level 判定
kicad-cli sch erc --severity-error --exit-code-violations \
  --output /tmp/imcp-hub-erc-error.rpt \
  imcp_hub/pcb/main_board/imcp_hub_main_board.kicad_sch

# SVG 出力（一時ディレクトリへ）
mkdir -p /tmp/imcp-hub-svg
kicad-cli sch export svg --output /tmp/imcp-hub-svg \
  imcp_hub/pcb/main_board/imcp_hub_main_board.kicad_sch

# PCB DRC（error と warning の両方を確認）
kicad-cli pcb drc --severity-all \
  --output /tmp/imcp-hub-drc.rpt \
  imcp_hub/pcb/main_board/imcp_hub_main_board.kicad_pcb

# CI と同じ PCB error-level 判定
kicad-cli pcb drc --severity-error --exit-code-violations \
  --output /tmp/imcp-hub-drc-error.rpt \
  imcp_hub/pcb/main_board/imcp_hub_main_board.kicad_pcb

# PCB SVG 出力（一時ディレクトリへ）
kicad-cli pcb export svg --page-size-mode 2 --exclude-drawing-sheet \
  --mode-single --layers "F.Cu,B.Cu,F.Silkscreen,B.Silkscreen,Edge.Cuts" \
  --output /tmp/imcp-hub-pcb.svg \
  imcp_hub/pcb/main_board/imcp_hub_main_board.kicad_pcb

# BOM 出力（一時ディレクトリへ）
kicad-cli sch export bom \
  --fields 'Reference,Value,Footprint,QUANTITY,DNP' \
  --output /tmp/imcp-hub-bom.csv \
  imcp_hub/pcb/main_board/imcp_hub_main_board.kicad_sch
```

CI では `kicad-hub-board` job が回路図 ERC error 0、PCB DRC error 0、SVG 可視化を確認する。`docs/kicad.md` も参照。

## 未確認・今後の対象

- 実機での導通、電源電圧、信号波形、終端・バイアス効果は未確認。
- ユニバーサル基板現物への穴位置・コネクタ干渉・ジャンパ配線の実装確認は未実施（PCBレイアウトはDRC検証済みの参考配置）。
- M78AR05-1の1A連続出力時のリップル・発熱・入力電圧余裕、F1/F2の実動作、ケーブル電圧降下は実機確認が必要。
- 8個のchildコネクタは1本のRS-485バスを共有する。追加の独立ポートが必要な場合はUART数（RP2040の標準UARTは2系統）とトランシーバ追加の再設計が必要。
- 下流機器はバス+5Vへ逆給電しない。
- 衝突回避・再送・Joinの同時発生時の扱いはプロトコル／ファームウェア側で検証する。
- 基板設計は #15、筐体は #16、firmware／Manager通信は #13/#17 の対象。
- 秋月の在庫状況は確認時点（2026-12-22）のものであり、発注時に再確認する。
