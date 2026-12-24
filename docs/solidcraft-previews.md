# SolidCraft 変更プレビュー

PR で SolidCraft の設計ファイル（`.solidcraft` / `.sc`）が変わったとき、変更前後の 3D モデルを PNG で並べたコメントを自動投稿します。画像はレビュー用のスナップショットであり、STEP/STL の正本ではありません。

現時点でリポジトリ内の `.solidcraft` / `.sc` ファイルは 0 件です。Upper Panel DDI の機械図面は DXF（[`upper_panel_ddi/mechanical/case/upper_panel_ddi_case.dxf`](../upper_panel_ddi/mechanical/case/upper_panel_ddi_case.dxf)）として管理しており、SolidCraft プレビューの対象外です。DXF の位置づけ・単位・今後の 3D 配置方針は [`upper_panel_ddi/mechanical/README.md`](../upper_panel_ddi/mechanical/README.md) を参照してください。

## 動作

1. **SolidCraft previews**（`.github/workflows/solidcraft-previews.yml`）
   - `pull_request` で実行し、書き込み権限は持ちません。
   - PR の **merge-base** と head の両方から設計ファイルを取り出し、同じ設定で `solidcraft-cli snapshot` を実行します。
   - PNG と `manifest.json` を `solidcraft-previews` artifact に保存します。変更前の画像もここで生成します。
2. **SolidCraft preview comment**（`.github/workflows/solidcraft-preview-comment.yml`）
   - `workflow_run` で上のワークフロー完了時に実行します。
   - default branch の信頼済みスクリプトだけを checkout し、artifact の manifest と PNG を検証します。
   - PNG を `ci-solidcraft-previews/pr-<番号>` ブランチへコミットし、PR コメントを 1 つ作成・更新します。

PR 側のコードに書き込み権限やシークレットを与えないため、KiCad プレビューと同じ 2 段構成にしています。

## レンダリング条件

- ビューは `iso` 固定、グリッドと原点軸は非表示、`1280x960`、品質は `normal`。
- 変更前後で同じ CLI・同じ引数を使います。比較の基準は base ブランチの先端ではなく merge-base です。
- CLI は workflow の `env` でバージョンと SHA256 を固定しています（2026-12 時点は `0.54.1`）。
- Linux ランナーには `mesa-vulkan-drivers` と `libvulkan1` を導入し、`SOLIDCRAFT_GPU=auto` で実行します。GPU が使えない場合は lavapipe または CPU ラスタライザにフォールバックし、使用したレンダラーを manifest に記録します。
- 1 ファイルあたり 180 秒、1 回の実行で最大 20 ファイル（パス順）、レンダリング全体で 20 分の上限を設けています。上限を超えたファイルはコメントに表示されます。

## コメント

コメントは `<!-- homecockpit-solidcraft-previews -->` をマーカーにし、同じ PR では既存コメントを更新します。

- 変更前 / 変更後の 2 列で表示します。
- 新規追加・削除・レンダリング失敗は表の中で明示します。
- Actions の実行結果と、PNG をまとめた artifact へのリンクを含みます。
- 対象ファイルがなくなった場合は「プレビュー対象の SolidCraft 変更はありません」に更新します（既存コメントがある場合のみ）。

PNG は `ci-solidcraft-previews/pr-<番号>` ブランチに置かれ、コメントからはコミット SHA 経由の raw URL で参照します。KiCad の `ci-previews/pr-<番号>` とは分離しているため、両方のプレビューが同時に走っても競合しません。

PR が閉じられると [`.github/workflows/cleanup-ci-branches.yml`](../.github/workflows/cleanup-ci-branches.yml) が `ci-solidcraft-previews/pr-<番号>`（および KiCad 側の `ci-artifacts/pr-<番号>` / `ci-previews/pr-<番号>`）を削除します。

## CLI の更新

固定している SolidCraft CLI より新しい形式で保存された設計は開けません。コメントに「画像生成に失敗」と表示された場合は、次の手順で CLI を更新します。

1. [SolidCraft Releases](https://github.com/tangency-labs/solidcraft/releases) で新しいバージョンの `solidcraft-cli-<version>-linux-x86_64.tar.gz` と `SHA256SUMS.txt` を確認します。
2. `.github/workflows/solidcraft-previews.yml` の `SOLIDCRAFT_VERSION` と `SOLIDCRAFT_SHA256` を更新します。SHA256 は `SHA256SUMS.txt` の `solidcraft-cli-<version>-linux-x86_64.tar.gz` の値です。
3. ローカルで `solidcraft-cli snapshot` が対象ファイルを開けることを確認します。
4. PR で `.solidcraft` または `.sc` を変更し、Actions のログと投稿された画像を確認します。

## ローカルでの確認

```sh
# merge-base と head の検出だけを実行
python3 .github/scripts/render-solidcraft-previews.py \
  --base <base-sha> --head <head-sha> --output /tmp/solidcraft-previews --plan-only

# macOS などローカルの CLI でレンダリング
python3 .github/scripts/render-solidcraft-previews.py \
  --output /tmp/solidcraft-previews --cli "$(command -v solidcraft-cli)"
```

`--cli` は CI では既定の `solidcraft-cli` を使うため指定しません。出力先の `manifest.json` に画像名・レンダラー・エラーが記録されます。

## 制約

- `workflow_run` は default branch にワークフローが存在して初めて発火するため、この仕組みを追加した PR 自体ではコメントを確認できません。master へマージ後の PR で初回確認してください。
- fork からの PR はレンダリングのみ実行し、コメントは投稿しません（KiCad プレビューと同じ方針）。
- `.solidcraft` はリポジトリ内の任意のパス、`.sc` は `upper_panel_ddi/mechanical/` 配下のみをプレビュー対象のトリガーにします。無関係な `.sc` はワークフローを起動しません。
- 比較画像はモデルに自動フィットするため、バウンディングボックスが変わると前後でスケールも変わります。
- ピクセル差分のハイライトは生成しません。形状の判断は画像の目視と、必要に応じて設計ファイルの diff で行います。
