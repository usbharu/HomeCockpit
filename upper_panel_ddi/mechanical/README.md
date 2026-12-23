# Upper Panel DDI 機械部品

Upper Panel DDI の筐体・機械図面を管理します。現在の構成は次のとおりです。

| パス | 内容 |
| --- | --- |
| [`case/upper_panel_ddi_case.dxf`](case/upper_panel_ddi_case.dxf) | ケースの 2D 図面（DXF） |

## 図面の位置づけと単位

- DXF は 2D CAD 向けの交換・参照用図面です。基板外形は KiCad の `.kicad_pcb`（`Edge.Cuts`）を正本とし、DXF から基板形状を逆生成しません。
- 座標単位はミリメートル（DXF `$INSUNITS = 4`）です。CAD へ取り込むときは mm を指定してください。
- DXF は SolidCraft プレビューの対象外です。現時点でリポジトリ内の `.solidcraft` / `.sc` 設計ファイルは 0 件であるため、機械変更のプレビューは当面 DXF と図面レビューで確認します。詳細は [`../../docs/solidcraft-previews.md`](../../docs/solidcraft-previews.md) を参照してください。
- 図面を更新した場合は、外形寸法・穴位置・板厚などが基板とケースで一致するか確認します。

## 今後の 3D 配置方針

- 3D モデルの正本は SolidCraft の設計ファイル（`.solidcraft` / `.sc`）とし、`upper_panel_ddi/mechanical/case/3d/` に配置する予定です。配置後は PR の SolidCraft プレビューで変更前後のモデルを確認し、DXF は 2D 図面として必要に応じて併記します。
- 3D モデルを追加するまでは、[`case/upper_panel_ddi_case.dxf`](case/upper_panel_ddi_case.dxf) を機械形状の参照図面として扱います。
- 3D 配置を追加した時点で、[`../README.md`](../README.md) の構成表と [`../../docs/solidcraft-previews.md`](../../docs/solidcraft-previews.md) の「0 件」の記載を更新します。
