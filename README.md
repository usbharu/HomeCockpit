# HomeCockpit

HomeCockpit は、DCS World 向けの自作コックピット周辺機器（Upper Panel DDI）の基板・機械設計、RP2040 / RP235x 向けファームウェア、IMCP / HCP プロトコル、およびホスト側の Manager アプリケーションを管理するリポジトリです。

## 構成

```text
HomeCockpit/
├── imcp/                         IMCP core / adapter とテスト
├── dcs-bios-rs/                  DCS-BIOS フレームの parser / import command
├── utils/                        imcp-cli と upper-panel-ddi-mock
├── firmware/
│   ├── hcp/                      HCP application protocol
│   ├── homecockpit_firmware_base/ 共通 firmware runtime helper
│   ├── upper_panel_ddi/          Upper Panel DDI 実機 firmware
│   └── lib/                      Embassy / Trouble submodule と CYW43 firmware
├── manager/                      Tauri 2 + Next.js デスクトップアプリ
│   └── src-tauri/                Rust backend
├── upper_panel_ddi/
│   ├── pcb/button_panel/         Upper Panel ボタン基板
│   ├── pcb/main_board/           Upper Panel メイン基板
│   └── mechanical/               筐体 DXF と 3D 配置方針
├── HomeCockpit.kicad_sym         共有シンボルライブラリ
├── Library.pretty/               共有フットプリントライブラリ
├── docs/                         調査・KiCad・リリース・プレビュー手順
├── .agents/skills/               エージェント向け手順
├── .github/workflows/            CI / Release / プレビュー
└── Makefile                      一括ローカル検証
```

| 対象 | 正本・入口 |
| --- | --- |
| リポジトリ全体の作業規約 | [`AGENTS.md`](AGENTS.md) |
| 不具合調査の範囲と観測点 | [`docs/debugging-scope.md`](docs/debugging-scope.md) |
| IMCP / HCP プロトコル | [`imcp/AGENTS.md`](imcp/AGENTS.md)、[`firmware/hcp/README.md`](firmware/hcp/README.md)、[`.agents/skills/imcp-protocol/SKILL.md`](.agents/skills/imcp-protocol/SKILL.md) |
| Firmware | [`firmware/AGENTS.md`](firmware/AGENTS.md)、[`firmware/upper_panel_ddi/README.md`](firmware/upper_panel_ddi/README.md)、[`firmware/homecockpit_firmware_base/README.md`](firmware/homecockpit_firmware_base/README.md) |
| Manager | [`manager/AGENTS.md`](manager/AGENTS.md)、[`manager/README.md`](manager/README.md) |
| KiCad 設計・共有ライブラリ | [`docs/kicad.md`](docs/kicad.md)、[`upper_panel_ddi/README.md`](upper_panel_ddi/README.md)、[`upper_panel_ddi/mechanical/README.md`](upper_panel_ddi/mechanical/README.md) |
| プレビュー | [`docs/solidcraft-previews.md`](docs/solidcraft-previews.md) |
| リリース手順 | [`docs/release.md`](docs/release.md)、[`.github/workflows/release.yml`](.github/workflows/release.yml) |
| CI と検証コマンド | [`.github/workflows/ci.yml`](.github/workflows/ci.yml) |

## 前提ツール

- Rust stable（ルートの [`rust-toolchain.toml`](rust-toolchain.toml) で `rustfmt` / `clippy` を指定）
  - 実機 firmware では対象 MCU に応じて `thumbv6m-none-eabi` / `thumbv8m.main-none-eabihf` を追加します。
  - 書き込み・実機確認には `probe-rs` を使用します（[`pico-rust-probe-rs`](.agents/skills/pico-rust-probe-rs/SKILL.md)）。
- Node.js 26 と pnpm `12.30.1`（Manager frontend）
- Python 3（`.github/scripts` の検証スクリプト）
- KiCad 10.0.5 以降（`.kicad_sch` / `.kicad_pcb` の編集と `kicad-cli`）
- Docker（CI と同じ KiCad コンテナでローカル検証する場合）
- Linux では `utils` / Manager backend のビルドに native dependency（`libudev-dev`、Tauri の GTK/WebKit 系パッケージなど）が必要です。正確な一覧は [`.github/workflows/ci.yml`](.github/workflows/ci.yml) を参照してください。

## クイックスタート

```sh
git clone --recurse-submodules <repository-url> HomeCockpit
cd HomeCockpit
rustup component add rustfmt clippy
make check-all
```

`make` のおもなターゲット:

| ターゲット | 内容 |
| --- | --- |
| `make check-rust` | 独立した各 Cargo project の test / format / Clippy（`upper_panel_ddi` はホスト test / fmt のみ） |
| `make check-scripts` | `.github/scripts` の Python / Node 単体テスト |
| `make check-manager` | Manager frontend の依存インストールと production build |
| `make check-all` | 上記すべて |
| `make check-imcp` など | 個別 Cargo project のみ検証 |

`make check-rust` が `firmware/upper_panel_ddi` で実行するのはホスト向けの test と fmt のみです。RP2040（`thumbv6m-none-eabi`）/ RP235x（`thumbv8m.main-none-eabihf`）向けのクロスビルド・Clippy、Kani 証明、`cargo-mutants` は `make` の対象外で、[CI workflow](.github/workflows/ci.yml) の各 job で実行します。

実機ファームウェアのビルド・書き込み・観測手順は [`firmware/upper_panel_ddi/README.md`](firmware/upper_panel_ddi/README.md) と [`firmware/AGENTS.md`](firmware/AGENTS.md) を参照してください。ハードウェア実機を使っていない検証は、実機確認済みとして扱いません。

Manager の開発:

```sh
cd manager
pnpm install --frozen-lockfile
pnpm run build
# Tauri desktop app は manager/ で `pnpm tauri dev` / `pnpm tauri build`
```

KiCad の ERC / DRC:

```sh
kicad-cli sch erc --severity-error --exit-code-violations \
  --output /tmp/main-board-erc.rpt \
  upper_panel_ddi/pcb/main_board/upper_panel_ddi_main_board.kicad_sch
kicad-cli pcb drc --severity-error --exit-code-violations \
  --output /tmp/button-panel-drc.rpt \
  upper_panel_ddi/pcb/button_panel/upper_panel_ddi_button_panel.kicad_pcb
```

詳細は [`docs/kicad.md`](docs/kicad.md) を参照してください。

## ライセンス

このリポジトリは [MIT License](LICENSE-MIT) または [Apache License 2.0](LICENSE-APACHE) のデュアルライセンスです。`firmware/lib/` の submodule や `firmware/lib/cyw43-firmware/` の upstream firmware など、第三者由来のファイルは各ライセンスに従います。
