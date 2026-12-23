# homecockpit_firmware_base

HomeCockpit の各 firmware crate で共通利用するランタイム補助 crate です。

## 役割

- `hcp` を使った共通 packet 生成
- IMCP 上での送信先など、HomeCockpit firmware 共通の前提定義
- デバイスごとの runtime state 管理
  - 割り当て済み address
  - `ControlEvent` の sequence 採番

`hcp` は wire protocol 定義だけを持ちます。  
`homecockpit_firmware_base` はその上で使う実装補助を持ちます。

## 含めるもの

- `DeviceRuntimeState`
- `DeviceDescriptor`
- `build_device_hello_packet`
- `build_button_control_event`
- `encode_set_frame`
- `try_assign_address_from_frame`
- `try_release_address_from_frame`
- `apply_master_application_frame`
- `control_id_from_matrix_position`

## アドレス・フレーム境界の不変条件

- 割り当て可能な IMCP client address は `0x02..=0xFE` です。`0x00`（未割り当て）、`0x01`（master）、`0xFF`（broadcast）は予約値です。
- `DeviceRuntimeState::assign_address(address)` は予約値や範囲外の値を `Err(FirmwareBaseError::InvalidAddress(address))` で拒否し、`address` / `next_control_seq` / `last_display_seq` を変更しません。成功時は ControlEvent sequence と `last_display_seq` をリセットします。
- `try_assign_address_from_frame` は、`imcp::ImcpClient::read_tick` による `NotReady` / `Joining(own_id)` / `Ready` の状態判定と `SetAddress.id` 照合を通過済みのフレームだけを渡す前提です（既存 API 互換のため戻り値は `Option` のまま）。受け取ったフレームに対して送信元 master `0x01`、宛先 `Address::Unicast(0x00)`、payload が `SetAddress`、address が `0x02..=0xFE` であることを再検証し、不正なら `None` を返して状態を変更しません。
- `try_release_address_from_frame` は、送信元が master `0x01`、宛先が現在割り当て済みアドレスのユニキャスト（`Address::Unicast(current)`）、payload の address が現在値と一致する場合だけ解放します。未割り当て時や宛先が broadcast・別アドレスの場合は `None` を返します。
- `control_id_from_matrix_position(row, column, columns)` は `Option<u16>` を返し、`column >= columns` または計算オーバーフロー時は `None` です。呼び出し側は `None` をキーイベントとして送信しないでください。

## DisplayData 適用と last_display_seq のスコープ

`apply_master_application_frame` は送信元が master `0x01` のフレームだけを application として扱います。宛先フィルタ（割り当て済みアドレスへのユニキャストまたは broadcast）は `ImcpClient::read_tick` 側で実施される前提です。直接接続には送信元を書き換えるハブがないためです。IMCP の Data / Set 配送自体はマスター限定ではありません。

- `apply_master_application_frame` は `from_address` チェック直後に `state.address().is_none()` を早期リターンし、未割り当て時は `Set` / `Data` の HCP payload をデコードしません。
- `last_display_seq` のスコープは **デバイス（`DeviceRuntimeState`）単位** です。`DisplayTarget`（`Screen` / `Indicator`）ごとではなく、1 台の `DeviceRuntimeState` に単一の `u16` を持ち、全 target の `DisplayData.seq` が同じ単調増加系列を共有します。
- 新しい `DisplayData.seq` が `DisplayData::supersedes(last_display_seq)` を満たす場合だけ受理し、受理時のみ `last_display_seq` を更新します。古い・同一 seq は `AppliedDisplay.accepted == false` になります。
- `last_display_seq` は `assign_address` 成功時と `release_address` 時に `None` へ戻ります。

Master から `ReleaseAddress` を受けた場合、`try_release_address_from_frame` が runtime state の address、ControlEvent sequence、`last_display_seq` を破棄します。IMCP の client state 自体は core が `Ready` から `NotReady` へ遷移させます。自動再 Join は行わないため、再参加は device の再起動または transport 再接続で行います。

## 含めないもの

- デバイス固有の GPIO や matrix scan 実装
- 特定ボード専用の pin 配置
- 画面描画ロジック

## Example

```rust
use hcp::{Capabilities, DeviceKind, Version};
use homecockpit_firmware_base::{
    DeviceDescriptor, DeviceRuntimeState, FEATURE_CONTROL_EVENTS,
    build_button_control_event, build_device_hello_packet, encode_set_frame,
};

let descriptor = DeviceDescriptor {
    device_id: 0x5550_4449,
    device_kind: DeviceKind::UpperPanelDdi,
    firmware_version: Version { major: 0, minor: 1, patch: 0 },
    capabilities: Capabilities {
        displays: 0,
        controls: 20,
        features: FEATURE_CONTROL_EVENTS,
    },
};

let hello = build_device_hello_packet(descriptor);
let frame = encode_set_frame(0x02, &hello)?;

let mut state = DeviceRuntimeState::new();
state.assign_address(0x02)?;
let event = build_button_control_event(&mut state, 3, true)?;
let frame = encode_set_frame(0x02, &event)?;
```
