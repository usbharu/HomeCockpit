---
name: imcp-protocol
description: IMCP（Inter-Microcontroller Communication Protocol）のワイヤ仕様と意味論を分析・説明するためのスキル。IMCP、SOF/EOF/ESC、スタッフィング、XORチェックサム、Seq、Join、SetAddress、ReleaseAddress、ACK/Pong、アドレス割り当て、再送、master応答待ちLRU、フレーム破損、状態遷移が話題になった場合に必ず使い、バイト列の復元、妥当性検証、相互接続上の矛盾や境界条件を整理する。
---

# Skill: IMCP プロトコル仕様

このスキルは、IMCP のフレーム形式、アドレス体系、トランザクション、状態遷移、エラー回復をプロトコルの観点だけで扱う。回答では、ワイヤ上のバイト列とスタッフィング解除後の論理値を区別し、規定されている動作と未規定の動作を分けて説明する。

## 基本定数

| 名前 | 値 | 役割 |
| --- | --- | --- |
| `SOF` | `0xFE` | フレーム開始。フレーム境界ではエスケープしない |
| `EOF` | `0xFF` | フレーム終了。フレーム境界ではエスケープしない |
| `ESC` | `0xFD` | フレーム内部の予約バイトをスタッフィングする印 |
| `ESC_XOR` | `0x20` | 予約バイトの変換に使う XOR 値 |
| 最大ペイロード長 | `128` bytes | `Data` と `Set` の最大論理ペイロード長 |
| 最大応答待ち数 | `8` | Master が ACK/Pong 待ちで保持できるフレーム数 |
| 最大送信回数 | `3` | 初回を含む応答待ちフレームの送信上限 |

## フレーム形式

ワイヤ上の順序は次のとおり。

```text
SOF | To | From | Type | Seq (4, LE) | Payload Length (2, LE) | Payload | Checksum | EOF
```

- `SOF` と `EOF` は各 1 byte で、フレーム境界としてそのまま送る。
- `To`、`From`、`Type`、`Seq`、`Payload Length`、`Payload`、`Checksum` はフレーム内部の論理フィールドである。
- ヘッダーは `To` 1 byte、`From` 1 byte、`Type` 1 byte、`Seq` 4 bytes、`Payload Length` 2 bytes の合計 9 bytes。
- `Seq` は全フレームに付く unsigned 32-bit little-endian の管理番号である。
- ペイロード長はスタッフィング解除後のペイロード長を unsigned 16-bit little-endian で表す。
- 最小の論理フレーム内部長はヘッダー 9 bytes + チェックサム 1 byte = 10 bytes。
- 最大の論理フレーム内部長は `9 + 128 + 1 = 138` bytes。全ての内部 byte がスタッフィングされる上限を含めた最大ワイヤ長は `2 + 138 * 2 = 278` bytes。

### 管理番号 `Seq`

- `Seq` は送信元ノードごとのローカル番号である。Master と各 client は独立した `next_seq: u32` を持つ。
- 新規送信ごとに `Seq` を 1 増やす。`u32::MAX` の次は `0` に戻る。
- 再送は最初に送ったフレームの `Seq` を再利用する。再送のたびに新しい `Seq` を振ってはならない。
- 応答フレーム自身も自前の `Seq` を持つ。ACK は `acked_seq`、Pong は `ping_seq` で対象フレームの `Seq` を示す。
- 受信側は `(送信元アドレス, Seq)` の組で応答を照合する。`Seq` が一致しない ACK/Pong は、再送切れ後の遅延応答または重複として無視する。
- `Seq` が一致するのに送信元アドレスが一致しない ACK/Pong は `UnexpectedAck` として扱い、保留状態を変更しない。
- `Frame::new` で作ったフレームを `Imcp::write_tick` に渡す場合、`Seq` は送信時に採番される。IMCP 状態機械を通さず直接 encode する場合は `Frame::with_seq` で明示する。

### チェックサム

チェックサムは、スタッフィング前の `To` からペイロード末尾までを XOR した 1 byte である。`Seq` も計算対象に含む。

```text
Checksum = To ^ From ^ Type ^ Seq[0] ^ Seq[1] ^ Seq[2] ^ Seq[3]
           ^ LengthLo ^ LengthHi ^ Payload[0] ^ ... ^ Payload[n-1]
```

`SOF`、`EOF`、チェックサム自身は計算対象に含めない。受信時は長さを検証した後、スタッフィング解除済みの論理 byte 列で XOR を再計算する。

## スタッフィングと再同期

フレーム内部で `SOF`、`EOF`、`ESC` を表す場合だけ、次の変換を行う。

| 論理 byte | ワイヤ上の 2 bytes |
| --- | --- |
| `0xFE` (`SOF`) | `0xFD 0xDE` |
| `0xFF` (`EOF`) | `0xFD 0xDF` |
| `0xFD` (`ESC`) | `0xFD 0xDD` |

- フレーム内部の予約 byte は必ず `ESC` と変換後 byte の組にする。
- `ESC` の直後に有効なのは `0xDE`、`0xDF`、`0xDD` の 3 種類だけである。その他の byte は不正なエスケープシーケンスとする。
- `ESC` だけで入力が終わった場合は未完成フレームであり、次の入力を待つ。
- フレーム外の byte は次の `SOF` まで無視する。
- 受信中にエスケープされていない `SOF` が現れた場合、途中のフレームを破棄し、その `SOF` から新しいフレームを開始する。
- 不正なエスケープシーケンスやバッファ長超過が発生した場合、破損したフレームを破棄する。後続に `SOF` があればそこから再同期する。
- `EOF` はエスケープされていない場合だけ終端と解釈する。終端で論理フレームを検証し、チェックサム・長さ・種別・ペイロード形状のいずれかが不正ならそのフレームを拒否する。

## アドレス体系

| 値 | 意味 | 用途 |
| --- | --- | --- |
| `0x00` | 未割り当て | Join の送信元、SetAddress の送信先 |
| `0x01` | Master | 割り当て管理と通常の制御元 |
| `0x02`–`0xFE` | 割り当て済みユニキャスト | クライアントの通常アドレス |
| `0xFF` | Broadcast | 全ノード宛て |

- `0x00`、`0x01`、`0xFF` はクライアントへの割り当て先にしてはならない。
- Join は未割り当てアドレスから Master (`0x01`) へ送る。Master は `From=0x00` かつ `To=Unicast(0x01)` の Join だけを割り当て対象にする。Broadcast 宛てや別アドレス宛ての Join は無視する。
- SetAddress は Master (`0x01`) から未割り当てアドレス (`0x00`) へ送る。クライアントは `From != 0x01`、Broadcast 宛て、`0x00` 以外の宛先の SetAddress を無視する。Master は SetAddress 自体を `InvalidFrameType(SetAddress)` で拒否する。割り当て後も同じフレームを再送できるよう、Ready 状態の対象クライアントは `To=Unicast(0x00)` かつ内容が一致する SetAddress を受け付ける。
- `NotReady` のクライアントは SetAddress を含むすべてのフレームを無視する（エラーにしない）。`Joining` のクライアント（自アドレス `0x00`）は `To=Unicast(0x00)` の SetAddress だけを受理対象とし、それ以外の `To=0x00` フレームや Broadcast の Set/Ping/Data/Ack/Pong/ReleaseAddress は無視する。未割り当ての間は `From=0x00` で ACK/Pong を返さない。
- 割り当て済みの Ready クライアントは、自分宛てまたは Broadcast のフレームと、`To=Unicast(0x00)` の SetAddress を受理対象とする。他クライアント向けの SetAddress（`id` または `address` が一致しない）はエラーにせず無視する。
- 宛先が自分のユニキャストでも Broadcast でもないフレームは、破損ではなく対象外のフレームとして無視する。

## フレーム種別とペイロード

| Type | 論理ペイロード | 長さ | 意味 |
| ---: | --- | ---: | --- |
| `0` | なし | `0` | Ping。受信側は Pong を返す |
| `1` | `ping_seq: u32` | `4` | Pong。対応する Ping の Seq |
| `2` | `acked_seq: u32` | `4` | ACK。対応するフレームの Seq |
| `3` | `id: u32` little-endian | `4` | Join 要求 |
| `4` | `address: u8` + `id: u32` little-endian | `5` | アドレス割り当て |
| `5` | 任意の byte 列 | `0`–`128` | Data |
| `6` | 任意の byte 列 | `0`–`128` | Set。通常の要求として ACK 対象 |
| `7` | `address: u8` | `1` | ReleaseAddress。Master から client へ |

固定長種別では、ペイロード長が表の値と一致しなければならない。`Data` と `Set` の長さは最大 128 bytes で、ヘッダーの長さは常にスタッフィング前の値を示す。

## ACK、Pong、応答待ち

- ユニキャストの `Set` を受信した側は、送信元へ `Ack(acked_seq = 受信フレームの Seq)` を返す。
- Broadcast の `Set` を受信した各 client も ACK を返す。Master は Broadcast に対する ACK を個別の完了通知として扱わず、応答待ち LRU には登録しない。
- SetAddress の送信先は `0x00` だが、割り当てを受けた client の ACK の送信元は割り当て後のアドレスになる。Master は `acked_seq` と送信元が割り当て先アドレスであることを照合する。
- ReleaseAddress の ACK は、解放対象アドレスからの送信元と `acked_seq` で照合する。
- Ping には ACK ではなく `Pong(ping_seq = Ping の Seq)` を返す。
- Join は通常の ACK を返さず、Master が SetAddress を送ることで割り当てトランザクションを進める。
- ACK/Pong の対象 Seq が見つからない場合は、再送切れ・重複・対象外として無視する。Master をエラー停止させない。
- SetAddress の再送は状態を変えずに ACK を再送する。Set の再送も ACK を返すが、アプリケーション処理の重複抑制は HCP の sequence など上位層に依存する。ACK 自身の `Seq` は新しくてよいが、`acked_seq` は要求の `Seq` を保つ。
- クライアントが送信するユニキャスト `Set` は、初回を含め最大 3 回送信する。上限到達時は保留フレームと再送カウンタをクリアし、`PendingFrameExhausted` を返す。ACK を受けるとカウンタはリセットされる。
- クライアントの `Join` は再送上限の対象にせず、Master から SetAddress を受けるまで同じ `Seq` のまま再送を継続する（Master より先に起動しても参加できる）。
- `try_receive_urgent` は ACK/Pong などの応答送信を優先するための経路である。保留中の Join/Set があるとき、非応答フレームで保留フレームを上書きしない。

### Master の応答待ち LRU

Master は ACK/Pong を待つフレームを固定長 LRU で管理する。

- 対象は unicast `Set`、`SetAddress`、`ReleaseAddress`、unicast `Ping`。
- 新規送信を MRU 側へ追加し、再送は LRU 側から選ぶ。再送したエントリは MRU 側へ戻す。
- LRU が満杯のときは最も古いエントリを eviction する。
- 初回を含めて最大 3 回送信する。上限に達したエントリは破棄する。
- eviction または送信上限で破棄した場合、`Set` は単に破棄する。`SetAddress` は保留中の割り当て情報を消すが、割り当て先アドレスは reserved のまま保持する。`ReleaseAddress` は解放処理を取り消し、アドレスは使用中のまま保持する。
- 再送の実行間隔は core の時計では決めない。CLI は 250 ms 間隔で `retry_tick` を呼ぶ。adapter が master を実装する場合は、同じ間隔を外側で駆動する。
- ACK/Pong は受信時に LRU から該当エントリだけを削除する。他の保留エントリは変更しない。

## アドレス割り当てと再利用

- Master は `0x02`–`0xFE` の 253 bit を使用中 bitmap で管理する。
- 割り当ては最も小さい空きアドレスを選ぶ。単調増加カーソルは使わない。
- SetAddress の ACK で割り当てが確定する。アドレスは使用中のまま。
- SetAddress の ACK が得られない場合、そのアドレスは reserved のまま保持し、次の割り当てには使わない。
- ReleaseAddress の ACK が得られたときだけ、使用中 bit を落として再利用可能にする。
- ReleaseAddress の ACK が得られない場合、client は `NotReady`、Master はアドレスを reserved のまま保持する。lease/TTL による自動回収はない。
- ReleaseAddress の送信中は releasing bit を立て、同じアドレスへの二重 ReleaseAddress を防ぐ。
- Master は SetAddress が保留中のアドレスを ReleaseAddress の対象にしない。

## 状態遷移

### クライアント

```text
NotReady -- Join(id) --> Joining(id)
Joining(id) -- Master から一致する SetAddress --> Ready(id)
Ready(id) -- ReleaseAddress(address == self.address) --> Ack 送信後に NotReady
Ready(id) -- 再 Join --> Joining(id)
```

- Join の送信元は常に `0x00`、送信先は `0x01`。
- `NotReady` 中は SetAddress を含むどのフレームも受理せず、状態を変更しない。
- Joining 中は、自分の `id` と一致し、Master (`From=0x01`) から未割り当て宛て (`To=Unicast(0x00)`) に届いた SetAddress だけを採用する。Broadcast 宛てや別宛先の SetAddress は無視する。
- SetAddress の割り当て先が `0x02`–`0xFE` 以外なら拒否する。
- 割り当てを採用したらクライアントアドレスを更新し、Ready へ遷移して `Ack(acked_seq = SetAddress の Seq)` を送る。
- Ready 中に同じ `id` と同じアドレスの SetAddress を受けた場合は状態を変えず、同じ ACK を再送する。`id` または割り当て先が自分と一致しない SetAddress は他クライアント向けとして無視し、エラーにしない。
- Ready 中に `To == self.address` かつ `payload.address == self.address` の ReleaseAddress を受けた場合だけ受理する。
  - ACK を送ってから `address = 0x00`、`NotReady` へ遷移する。
  - ACK の送信元は解放前のアドレスである。
  - 解放後は旧アドレス宛てのフレームに応答しない。
  - 同じ ReleaseAddress が再送されても、アドレスが `0x00` になっているため無視する。
  - 自動再 Join は行わない。再参加は device の再起動または transport 再接続で行う。
- `Joining` / `NotReady` で ReleaseAddress を受けても状態を変更しない。
- Join、SetAddress、ACK の `id`・宛先・送信元・Seq が一致しない場合は、別トランザクションとして混同しない。

### Master

```text
Join(id) -- 割り当て可能 --> pending assignment(id, address) + SetAddress を LRU へ
SetAddress -- Ack(acked_seq) --> 割り当て確定。アドレスは使用中のまま
SetAddress -- ACK なし/再送切れ/eviction --> 保留を破棄。アドレスは reserved
ReleaseAddress -- Ack(acked_seq) --> アドレスを free に戻す
ReleaseAddress -- ACK なし/再送切れ/eviction --> アドレスは使用中のまま
```

- Join は `From=0x00` かつ `To=Unicast(0x01)` である場合だけ割り当て対象とする。
- 割り当て先は使用中 bitmap の最小空きアドレス。枯渇時は `AddressPoolExhausted`。
- 同じ `id` の Join が保留中に再送された場合は、新しいアドレスを割り当てない。
- 別 `id` の Join は、保留中の割り当てが解消するまで無視する。
- 割り当て成功後も、Master は client の `id` とアドレスの対応を永続化しない。
- Ready の client が ReleaseAddress なしで再 Join した場合、Master は同じ `id` の旧アドレスを再利用せず、新しいアドレスを割り当てる。旧アドレスは使用中のまま残る。transport 再接続で `restart_client` を繰り返す構成ではこのリークが起きるため、明示的な ReleaseAddress または Master 再起動で回収する。

## Master 再起動と無応答 client の制約

- Master の使用中 bitmap と保留応答 LRU はプロセス内だけに存在する。
- Master を再起動すると bitmap は空に戻る。旧 Master で Ready のまま残った client がいる場合、`0x02` から再割り当てしてアドレスが衝突し得る。
- 安全に再起動するには、Master 起動前に全 client を再起動するか、bus を初期化して全 client を Join させる。
- ReleaseAddress の ACK を失った client は `NotReady`、Master はそのアドレスを reserved のまま保持する。lease/TTL、generation/epoch、永続化された割り当て表はこのプロトコルに含まれない。
- これらの制約は「安全側に倒す」設計であり、ACK なしでアドレスを再利用してはならない。

## 妥当性検証

フレームを判定するときは、次の順序で論理的に確認する。

1. 境界を確認し、SOF/EOF をフレーム内部のデータとして数えない。
2. ESC の組を解除し、予約 byte の不正な生出現や不正な変換を拒否する。
3. 論理 byte 列の XOR チェックサムを確認する。Seq を含める。
4. ヘッダーの 16-bit little-endian ペイロード長と、解除後の実長を比較する。
5. Type が 0–7 のいずれかであることを確認する。
6. Type ごとの固定長・最大長を確認する。
7. 宛先、送信元、Seq、ペイロード内容を現在の状態と照合する。
8. 不正フレーム、対象外フレーム、正当な重複フレームを別々に分類する。

典型的な拒否理由は、`InvalidChecksum`、未知の Type、`InvalidPayloadLength`、`FrameBufferTooSmall`、`InvalidEscapeSequence`、予約済みアドレスへの割り当てである。エラーの後は、後続の SOF から独立したフレームとして再解析する。

## 標準例

### Ping

`To=0x01`、`From=0x02`、`Seq=0x01020304` の Ping の論理内部列は次のとおり。

```text
01 02 00 04 03 02 01 00 00 07
```

`07` は `To ^ From ^ Type ^ Seq ^ Length`。ワイヤ上の完全なフレームは次のとおりで、予約 byte がないため追加のスタッフィングはない。

```text
FE 01 02 00 04 03 02 01 00 00 07 FF
```

### FE を含む Data

ペイロードに論理 `0xFE` が含まれる場合、ワイヤ上では `FD DE` になる。チェックサムは変換前の論理 `0xFE` を使って計算し、`FD` や `DE` を計算対象にしない。`Seq` の各 byte もチェックサム対象である。

## 互換性

この形式は旧 IMCP と互換性がない。Type 0–6 の番号は旧形式と同じで、7 が追加されただけである。一方で、ヘッダー長、Length の位置、Seq フィールド、ACK/Pong の payload が変わるため、旧 node と新 node を同じ bus に混在させない。capability negotiation は行わず、全 node を同時に更新する。
