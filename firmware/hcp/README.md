# HCP

`hcp` は HomeCockpit 向けのアプリケーション層プロトコル crate です。  
IMCP の `FramePayload::Data` と `FramePayload::Set` の中に載せる payload を定義します。

## Purpose

- `Data`: PC -> cockpit device の高頻度な表示更新
- `Set`: 双方向の確実配送メッセージ
  - device -> PC の自己紹介
  - device -> PC の操作イベント

HCP 自体は IMCP の下位 transport を持ちません。  
IMCP の ACK / retry をそのまま利用する前提です。

## Wire Format (v2)

現在のプロトコルバージョンは `APP_PROTOCOL_VERSION = 2` です。  
HCP v2 は `postcard` の自動 derive ではなく、**バージョン先頭・明示タグ・固定 Little-Endian** の
バイナリ形式を使います。Rust 型の `serde::{Serialize, Deserialize}` derive は Manager の
JSON / MCP 表現のために残していますが、wire encoding には使いません。

- 最大 payload 長: `MAX_PAYLOAD_SIZE = 128` bytes（HCP packet 全体）
- 1 HCP packet は 1 IMCP payload に収まります。分割送信や再構成は扱いません。
- マルチバイト整数はすべて Little-Endian です。

### 共通エンベロープ

| Offset | 型 | 内容 |
| --- | --- | --- |
| 0 | `u8` | `version`（`0x02` 固定） |
| 1 | `u8` | packet kind タグ |

packet kind タグ:

| 値 | 種別 |
| --- | --- |
| `0x01` | `DisplayData` |
| `0x02` | `DeviceHello` |
| `0x03` | `ControlEvent` |

デコード入口の検証順:

1. `bytes.len() <= MAX_PAYLOAD_SIZE` を検証する（超過は `Deserialize`）。
2. 0 バイトなら `Deserialize` を返す。
3. Byte 0（`version`）が `APP_PROTOCOL_VERSION` でなければ、payload を解析する前に
   `UnsupportedVersion(version)` を返す。
4. kind タグ以降を解析し、末尾に未消費バイトが 1 バイトでも残れば `TrailingBytes` を返す。

### `DisplayData`（kind `0x01`）

| フィールド | 型 | 内容 |
| --- | --- | --- |
| `seq` | `u16` | 単調増加のシーケンス番号 |
| `target` タグ | `u8` | `0x01 = Screen`, `0x02 = Indicator` |
| `target` 値 | `u8` / `u16` | `Screen(u8)` または `Indicator(u16)` |
| `payload` タグ | `u8` | `0x01 = Text`, `0x02 = Bytes` |
| `payload` 内容 | 下記 | Text / Bytes のどちらか |

`Text`（payload タグ `0x01`）:

| フィールド | 型 | 内容 |
| --- | --- | --- |
| `format` | `u8` | `0x01 = Plain` |
| `len` | `u8` | UTF-8 バイト長 |
| `content` | `[u8; len]` | 有効な UTF-8。最大 `MAX_DISPLAY_TEXT_BYTES` |

`Bytes`（payload タグ `0x02`）:

| フィールド | 型 | 内容 |
| --- | --- | --- |
| `encoding` | `u8` | `0x01 = MonoBitmap1bpp`, `0x02 = SegmentMap`, `0x03 = Utf8Text` |
| `len` | `u8` | データ長 |
| `data` | `[u8; len]` | 最大 `MAX_DISPLAY_BINARY_BYTES` |

実効最大内容長は、すべての `DisplayTarget` で packet 全体が 128 bytes に収まる値です。

- `MAX_DISPLAY_TEXT_BYTES = 118`
- `MAX_DISPLAY_BINARY_BYTES = 118`
- `const` assert で `MAX_DISPLAY_*_BYTES + 10 <= MAX_PAYLOAD_SIZE` を保証しています
  （10 bytes = envelope 2 + seq 2 + target タグ 1 + Indicator 2 + payload タグ 1 +
  format/encoding 1 + len 1）。
- 内容長が上限を超えるエンコードは `BufferTooSmall` を返します。

`DisplayData::supersedes(previous_seq)` で、古い表示更新を捨てる判定に使えます。

`DisplayTarget`

- `Screen(u8)`
- `Indicator(u16)`

`DisplayPayload`

- `Text { format, content }`
- `Bytes { encoding, data }`

`ByteEncoding`

- `MonoBitmap1bpp`
- `SegmentMap`
- `Utf8Text`

### `DeviceHello`（kind `0x02`）

| フィールド | 型 | 内容 |
| --- | --- | --- |
| `device_id` | `u64` | デバイス固有の安定した ID |
| `device_kind` | `u16` | 下記 wire ID |
| `protocol_version` | `u8` | `APP_PROTOCOL_VERSION` と一致必須 |
| `firmware_version` | `u8, u8, u8` | major, minor, patch |
| `capabilities.displays` | `u8` | 表示数 |
| `capabilities.controls` | `u16` | 操作数 |
| `capabilities.features` | `u32` | feature bitmask |

`DeviceKind` wire ID:

| 値 | 型 |
| --- | --- |
| `0x0000` | `UpperPanelDdi` |
| `0x0001` | `ButtonPanel` |
| `0x0002` | `ImcpHub` |
| その他 | `DeviceKind::Unknown(id)` |

`DeviceKind` は `#[repr(u16)]` ではなく明示的な `to_wire_id` / `from_wire_id` で変換します。
`0x0000..=0x0002` 以外の ID は `DeviceKind::Unknown(id)` として損失なく往復します
（`0x0000..=0x0002` は予約値のため `Unknown` には使えません）。

`protocol_version` はエンコード・デコードの両方で `APP_PROTOCOL_VERSION` と照合し、
不一致は `UnsupportedVersion(actual)` を返します。

想定タイミング:

- IMCP の `Join`
- IMCP の `SetAddress`
- その後 `FramePayload::Set` で `DeviceHello`

`device_id` はデバイス固有の安定した ID です。  
`Join` に使う一時的な session ID とは別物として扱います。

### `ControlEvent`（kind `0x03`）

| フィールド | 型 | 内容 |
| --- | --- | --- |
| `seq` | `u16` | ControlEvent シーケンス番号 |
| `control_id` | `u16` | device ごとの操作 ID |
| `event` タグ | `u8` | 下記 |
| `event` 値 | 下記 | タグに応じた値 |

| タグ | `ControlValue` | 値 |
| --- | --- | --- |
| `0x01` | `Button { pressed }` | `u8`（`0` = false, `1` = true のみ許可） |
| `0x02` | `EncoderDelta { steps }` | `i8` |
| `0x03` | `Absolute { value }` | `i16` |
| `0x04` | `Toggle { state }` | `u8`（`0` = false, `1` = true のみ許可） |
| `0x05` | `RequestDeviceHello` | 値なし |

`0` / `1` 以外の bool 表現は `Deserialize` として拒否します。

`control_id` の意味は `device_kind` ごとに固定します。  
PC 側は `(device_kind, control_id)` で解釈してください。

プロトコル制御用の予約 control ID:

- `CONTROL_ID_REQUEST_DEVICE_HELLO = 0xFF00`

`ControlEvent { control_id: CONTROL_ID_REQUEST_DEVICE_HELLO, event: ControlValue::RequestDeviceHello }`
を受け取った側は、任意のタイミングで `DeviceHello` を再送できます。

## Message Types

### DisplayData

```rust
pub struct DisplayData {
    pub seq: u16,
    pub target: DisplayTarget,
    pub payload: DisplayPayload,
}
```

### DeviceHello

```rust
pub struct DeviceHello {
    pub device_id: u64,
    pub device_kind: DeviceKind,
    pub protocol_version: u8,
    pub firmware_version: Version,
    pub capabilities: Capabilities,
}
```

### ControlEvent

```rust
pub struct ControlEvent {
    pub seq: u16,
    pub control_id: u16,
    pub event: ControlValue,
}
```

## Public API

主要 API:

- `encode_data_packet(&DisplayData)`
- `encode_set_packet(&AppPacketKind)`
- `decode_app_packet(&[u8])`
- `decode_data_packet(&[u8])`
- `decode_set_packet(&[u8])`

エラーハンドリング:

- `BufferTooSmall`: 128 byte 制限または実効最大内容長を超えた
- `Deserialize`: 0 バイト、128 byte 超過、途中で切れた入力、未知タグ、不正な bool / UTF-8
- `TrailingBytes`: packet の後に未消費バイトが残っている
- `UnsupportedVersion`: 未対応の HCP version（エンベロープまたは `DeviceHello.protocol_version`）
- `InvalidDataPacketKind`: `Data` として不正な種別
- `InvalidSetPacketKind`: `Set` として不正な種別
- `Serialize`: その他のシリアライズ失敗

公開拡張 enum（`AppPacketError`, `AppPacketKind`, `DisplayTarget`, `DisplayPayload`,
`TextFormat`, `ByteEncoding`, `DeviceKind`, `ControlValue`）は `#[non_exhaustive]` です。
下流の match はワイルドカードを含めてください。

## Fixed Test Vectors

代表的な packet の wire bytes（hex）です。すべて version `0x02` で始まります。

| 内容 | バイト列 |
| --- | --- |
| `DisplayData` seq=0x1234, `Screen(1)`, `Text(Plain, "Hi")` | `02 01 34 12 01 01 01 01 02 48 69` |
| `DisplayData` seq=1, `Indicator(0x0102)`, `Bytes(MonoBitmap1bpp, [AA 55 F0])` | `02 01 01 00 02 02 01 02 01 03 AA 55 F0` |
| `DeviceHello` id=0x0123456789ABCDEF, `ButtonPanel`, v2, fw 1.2.3, displays=2, controls=20, features=3 | `02 02 EF CD AB 89 67 45 23 01 01 00 02 01 02 03 02 14 00 03 00 00 00` |
| `ControlEvent` seq=7, id=12, `Button(true)` | `02 03 07 00 0C 00 01 01` |
| `ControlEvent` seq=8, id=14, `EncoderDelta(-2)` | `02 03 08 00 0E 00 02 FE` |
| `ControlEvent` seq=9, id=0xFF00, `RequestDeviceHello` | `02 03 09 00 00 FF 05` |

## Example

```rust
use hcp::{
    AppPacketKind, Capabilities, ControlEvent, ControlValue, DeviceHello,
    DeviceKind, Version, CONTROL_ID_REQUEST_DEVICE_HELLO, encode_set_packet,
};

let hello = AppPacketKind::DeviceHello(DeviceHello {
    device_id: 0x0123_4567_89AB_CDEF,
    device_kind: DeviceKind::ImcpHub,
    protocol_version: hcp::APP_PROTOCOL_VERSION,
    firmware_version: Version { major: 0, minor: 1, patch: 0 },
    capabilities: Capabilities {
        displays: 0,
        controls: 20,
        features: 1,
    },
});

let bytes = encode_set_packet(&hello)?;

let event = AppPacketKind::ControlEvent(ControlEvent {
    seq: 1,
    control_id: 3,
    event: ControlValue::Button { pressed: true },
});

let bytes = encode_set_packet(&event)?;

let request_hello = AppPacketKind::ControlEvent(ControlEvent {
    seq: 2,
    control_id: CONTROL_ID_REQUEST_DEVICE_HELLO,
    event: ControlValue::RequestDeviceHello,
});

let bytes = encode_set_packet(&request_hello)?;
```

## DeviceKind::ImcpHub のワイヤ契約（現状）

`DeviceKind::ImcpHub` は wire ID `0x0002` で、`DeviceHello.device_kind` に載せて通知します。
現状は **experimental** であり、このリポジトリに専用の IMCP Hub firmware crate はありません。
Manager 側には Hub を root とする child 列挙・gateway 相関処理がありますが、実機 Hub の
firmware 実装は別途用意する前提です。

想定するワイヤ上の振る舞いと、現時点の Manager 実装:

- Hub は Manager から見ると 1 つの IMCP endpoint（root）として接続し、自身の `DeviceHello`
  （`device_kind = ImcpHub`）を返します。`device_id` は Hub 固有の安定 ID です。
  `protocol_version` は他の HCP デバイスと同じく `APP_PROTOCOL_VERSION`（v2）と一致必須です。
- 初期プローブの `enumerate_children_via_hub` は Hub の root address へ master `0x01` から
  `Set` で `ControlEvent { control_id: CONTROL_ID_REQUEST_DEVICE_HELLO,
  event: RequestDeviceHello }` をユニキャスト送信し、`IMCP_CHILD_ENUMERATION_TIMEOUT` 内に
  受信した `Set` の `DeviceHello` を調べます。`probed.device_id != hub.device_id` の
  `DeviceHello` はその Hub の child として列挙し、応答フレームに ACK を返します。この
  初期プローブは `Join` / `SetAddress` を処理しません。
- 常時リスナーの `run_endpoint_listener_session` は、`from_address == 0x00` の `Join` を
  観測すると master として child 用アドレスを割り当てて `SetAddress` を返し、pending な
  Hub discovery 文脈へ記録します。`Set` の `DeviceHello` には ACK を返し、gateway 相関は
  `gateway_for_device_hello` が `previous_gateway == Some(&pending_gateway)` を満たす場合
  だけ成立します。したがって、既知の同一 gateway を持たない新規 `device_id` は
  `"hub-child"` ではなく `"direct"` として扱われます（Hub 自身は `"hub"`）。
- アドレス空間は Hub 自身と child で IMCP の client アドレス `0x02..=0xFE` を共有します。
  `0x00`（未割り当て）、`0x01`（master）、`0xFF`（broadcast）は予約値です。Hub は
  自身と child が同じアドレスを使わないよう、Manager の割り当てを尊重する必要があります。
- Hub の `Capabilities`（displays / controls / features）は Hub 自体の能力を表し、child の
  能力は child の `DeviceHello` 側で通知します。
- 専用 Hub firmware crate が未実装の間、Hub 経路の実機検証は Hub hardware / firmware の
  所在と version を確認してから計画してください。Manager の Hub 列挙ロジックは
  `DeviceKind::ImcpHub` を返す互換デバイスに対してのみ有効です。

## Compatibility Notes

- HCP v2 は HCP v1（`postcard` 自動 derive）と wire 非互換です。v1 の packet を v2 として
  受理するフォールバックはありません。
- 受信側はエンベロープ Byte 0 が `APP_PROTOCOL_VERSION` と一致しない packet を payload 解析前に
  `UnsupportedVersion` で拒否します。`DeviceHello.protocol_version` の不一致も同じエラーです。
- producer（Manager, firmware, mock, CLI）と consumer は同一コミットで v2 へ移行します。
- 将来の拡張では、既存タグを維持したまま新タグや新 kind を追加し、未知タグを拒否します。
- `DeviceKind::Unknown(id)` により、未知のデバイス種別でも `DeviceHello` を損失なく中継できます。
  ただし `0x0000..=0x0002` は既知種別の予約 wire ID であり、`Unknown` にこれらを入れた値は
  エンコード時に `Serialize` エラーとして拒否されます。
- IMCP 自体の frame type や ACK 挙動は HCP では変更しません。
