# WeChat 4.x 本地数据库与字段支持矩阵

本文档记录 `wx-cli` 对微信 4.x `db_storage/` 目录下各 SQLCipher 4 本地数据库的接入状态、已提取字段与对应 CLI 命令，方便开发者和 Agent 快速确认能力边界。

> 所有命令均为**纯只读**操作，不修改微信本地数据库，也不模拟微信网络协议。

---

## 1. 总览：已接入数据库（14 类，覆盖全部分片）

| 数据库路径 | 状态 | 对应 CLI 命令 | 主要读取表与核心字段 |
|---|---|---|---|
| `message/message_N.db` | ✅ 已接入 | `history` / `context` / `record` / `calls` / `revoked` / `search` / `index` / `export` / `stats` / `report` / `digest` / `links` / `relations` / `extras` / `style` / `timeline` / `new-messages` / `attachments` / `watch` | `Msg_<md5>`（`local_id`, `local_type`, `create_time`, `real_sender_id`, `message_content`, `WCDB_CT_message_content`, `packed_info_data`）+ `Name2Id`；解析文本、图片、视频、语音及转文字缓存（`type=34`）、通话（`type=50`）、引用回复（`type=57`）、链接、合并聊天记录全展开（`type=19`）、文件（`type=6`）、表情及文案（`type=47`）、转账（`type=2000` `wcpayinfo`）、红包（`type=2001`）、小程序、撤回/系统消息 |
| `message/message_fts.db` | ✅ 已接入 | `search`（快路径） | `message_fts_v4_*_content` + `name2id`（避免扫描全部分片；另支持 `wx index` 自建本地 CJK FTS5 毫秒级索引） |
| `message/biz_message_N.db` | ✅ 已接入 | `biz-articles` / `articles` / `kb` | `Msg_<md5>` 公众号推文（标题、链接、摘要、封面、发布时间、接收时间、多图文展开，并支持抓正文与主题日报） |
| `message/media_N.db` | ✅ 已接入 | `media voice` / `media voice-list` / `attachments --kind voice` / `extract` | `VoiceInfo`（`chat_name_id`, `create_time`, `local_id`, `svr_id`, `voice_data`）+ `Name2Id`（支持剥离 `0x02` 头及解码 WAV） |
| `message/message_resource.db` | ✅ 已接入 | `extract`（图片） | `MessageResourceInfo` / `MessageResourceDetail` / `ChatName2Id` / `SenderName2Id`（定位 `msg/attach/.../*.dat` 并按 legacy XOR / V1 / V2 解码） |
| `hardlink/hardlink.db` | ✅ 已接入 | `attachments --kind video/file/all` + `extract` | `file_hardlink_info_v4`, `video_hardlink_info_v4`, `dir2id`（定位 `msg/file/` 与 `msg/video/` 下的明文原文件并保留原文件名提取） |
| `contact/contact.db` | ✅ 已接入 | `contacts` / `labels` / `members` / `common-groups` / `announcements` / `biz-accounts` | `contact`（`username`, `nick_name`, `remark`, `alias`, `encrypt_username`, `verify_flag`, `flag`, `delete_flag`, `quan_pin`, `remark_quan_pin`, `pin_yin_initial`, `remark_pin_yin_initial`, `description`, `extra_buffer` 签名与标签 ID）、`contact_label`、`chat_room`、`chatroom_member`、`chat_room_info_detail`（群公告/发布人/发布时间）、`biz_info`（已关注公众号） |
| `session/session.db` | ✅ 已接入 | `sessions` / `sessions --drafts` / `unread` / `new-messages` / `timeline` / `watch` | `SessionTable`（`username`, `unread_count`, `summary`, `last_timestamp`, `last_msg_type`, `last_msg_sender`, `last_sender_display_name`, `draft`, `is_hidden`）、`SessionNoContactInfoTable`（未命名群兜底标题） |
| `sns/sns.db` | ✅ 已接入 | `sns-feed` / `sns-search` / `sns-notifications` / `sns-collect` / `media sns` | `SnsTimeLine`（`tid`, `user_name`, `content` XML：正文、作者、时间、地点+修正 GPS 经纬度、来源 App、音乐分享、公众号文章/转发链接、小程序、视频号 `finderFeed`、图片/视频 CDN 参数与 ISAAC-64 解密、可选 LivePhoto 动态短视频）、`SnsMessage_tmp3`（点赞/评论通知，含 `from_*` 与 `to_*` 回复对象） |
| `head_image/head_image.db` | ✅ 已接入 | `avatars` / `sns-collect` | `head_image`（`username`, `md5`, `image_buffer`, `update_time`：全部 4 列，支持导出并在朋友圈离线 `index.html` 中展示） |
| `emoticon/emoticon.db` | ✅ 已接入 | `emoji list` / `emoji export` / `history` / `search` / `timeline` | `kStoreEmoticonPackageTable`、`kStoreEmoticonCaptionsTable`、`kNonStoreEmoticonTable`（表情包清单、离线 AES-128-CBC 导出，以及聊天记录 `type=47` 自动还原 `[表情: 文案]`） |
| `favorite/favorite.db` | ✅ 已接入 | `favorites` / `kb` | 收藏条目正文、标题、来源与类型 |
| `solitaire/solitaire.db` | ✅ 已接入 | `solitaires` | `Solitaire_<md5>`（`header`, `footer`, `content`, `active_time`，按群聊反查并解析编号接龙条目） |
| `general/general.db` | ✅ 已接入 | `friend-requests` | `FMessageTable`（好友申请方向、昵称、微信号、验证消息与来源） |

---

## 2. 未接入数据库（原因说明）

| 数据库路径 | 用途 | 未接入原因 |
|---|---|---|
| `contact/contact_fts.db` | 联系人 FTS 索引 | `contact.db` 主表体积小，daemon 启动后已驻留内存并按 mtime 自动刷新，直接查内存更快 |
| `favorite/favorite_fts.db` | 收藏 FTS 索引 | `favorite.db` 主表直接查询已足够快 |
| `chatbot/chatbot_message.db` | 内置客服 / AI 机器人会话 | 独立辅助通道，非常规联系人聊天 |
| `bizchat/bizchat.db` | 企微 / 公众号客服会话 | 多数个人账号几乎为空 |
| `third_app_icon/third_app_icon.db` | 第三方分享 App 图标缓存 | 仅用于客户端 UI 图标渲染 |
| `message/weclaw.db` | 客户端扩展占位库 | 非标准聊天消息数据 |

---

## 3. 已接入库中暂未展开的局部字段 / 边界

- **`sns/sns.db`**
  - 朋友圈**发帖人 IP / IP 属地**：微信服务端不下发也不存储在本地库，任何本地工具都无法获取。
  - **每条帖子的完整点赞/评论列表**：`SnsTimeLine` 不持久化他人互动明细（客户端点开时临时拉取）；本地仅 `SnsMessage_tmp3` 保存与当前账号相关的互动通知（已由 `wx sns-notifications` 支持）。
  - **广告表** `SnsAdTimeLine` 与内部游标表 `SnsMainTimeLineBreakFlag` / `SnsUserTimeLineBreakFlagV2`：刻意跳过。
- **`emoticon/emoticon.db`**
  - 商店表情本地加密打包容器 `business/emoticon/PersistStore/` 中的单张原图暂未解包；目前支持商店包清单、全部文案映射及本地缓存表情离线 AES-128-CBC 导出（`wx emoji export`）。
- **`favorite/favorite.db`**
  - 已支持收藏正文与元数据查询，收藏条目关联的本地附件文件尚未单独接入 `extract`。
- **内部索引/同步状态列**
  - 如 `FtsRange`、`FtsDeleteInfo`、`oplog`、`*_checkpoint_v4`、`break_flag`、`tid_heigh_bit`、`tid_low_bit` 等属于客户端内部维护状态，不包含用户可读数据。
