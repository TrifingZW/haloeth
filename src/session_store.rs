//! 会话文件：多会话的创建、读取、保存与列表。
//!
//! 存储位置由前端决定（默认系统数据目录，可自定义）；代理内核只认识 [`ContextSnapshot`]。
//! 每个会话一个 JSON 文件，写入采用「同目录临时文件 + 原子替换」，避免中断留下半个文件。

use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use agent::approval::{AllowRule, DirectoryGrant};
use agent::metrics::TokenUsage;
use agent::runtime::persist::{CONTEXT_VERSION, ContextSnapshot};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::ui::conversation::TranscriptEntry;

/// 会话文件格式版本。
pub const SESSION_VERSION: u32 = 1;

/// 默认会话标题。
pub const DEFAULT_TITLE: &str = "新会话";

/// 一个会话的全部持久化状态。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SessionFile {
    /// 格式版本。
    pub version: u32,
    /// 会话标识符，同时是文件名。
    pub id: String,
    /// 标题。
    pub title: String,
    /// 创建时间（Unix 毫秒）。
    pub created_at: u64,
    /// 最后更新时间（Unix 毫秒）。
    pub updated_at: u64,
    /// 该会话使用的提供商；为空时跟随全局配置。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub provider: Option<String>,
    /// 该会话使用的模型；为空时跟随全局配置。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    /// 会话级目录授权。
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub grants: Vec<DirectoryGrant>,
    /// 会话级「始终允许」规则。
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub rules: Vec<AllowRule>,
    /// 会话级功能状态：键为 `tool:name` / `mcp:name` / `skill:name`，缺省用全局默认值。
    #[serde(default, skip_serializing_if = "std::collections::BTreeMap::is_empty")]
    pub features: std::collections::BTreeMap<String, bool>,
    /// 显示记录。
    #[serde(default)]
    pub transcript: Vec<TranscriptEntry>,
    /// 执行上下文。
    #[serde(default)]
    pub context: ContextSnapshot,
    /// 累计 **Token** 用量。
    #[serde(default)]
    pub usage: TokenUsage,
    /// 按模型拆分的 **Token** 用量。
    #[serde(default, skip_serializing_if = "std::collections::BTreeMap::is_empty")]
    pub usage_by_model: std::collections::BTreeMap<String, TokenUsage>,
}

impl SessionFile {
    /// 创建一个空会话。
    pub fn new(provider: Option<String>, model: Option<String>) -> Self {
        let now = now_millis();
        Self {
            version: SESSION_VERSION,
            id: Uuid::new_v4().to_string(),
            title: DEFAULT_TITLE.to_owned(),
            created_at: now,
            updated_at: now,
            provider,
            model,
            grants: Vec::new(),
            rules: Vec::new(),
            features: std::collections::BTreeMap::new(),
            transcript: Vec::new(),
            context: ContextSnapshot::default(),
            usage: TokenUsage::default(),
            usage_by_model: std::collections::BTreeMap::new(),
        }
    }

    /// 文本消息数量。
    pub fn message_count(&self) -> usize {
        self.transcript.iter().filter(|entry| matches!(entry, TranscriptEntry::Text { .. })).count()
    }

    /// 以第一条用户消息生成默认标题；已有自定义标题时保持不变。
    pub fn suggest_title(&mut self) {
        if self.title != DEFAULT_TITLE && !self.title.trim().is_empty() {
            return;
        }
        let Some(first) = self.transcript.iter().find_map(|entry| match entry {
            TranscriptEntry::Text {
                role: crate::ui::conversation::ChatRole::User,
                text,
            } => Some(text),
            _ => None,
        }) else {
            return;
        };
        let title: String = first.chars().take(40).collect();
        self.title = title.trim().to_owned();
        if self.title.is_empty() {
            self.title = DEFAULT_TITLE.to_owned();
        }
    }
}

/// 会话列表项。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SessionSummary {
    /// 会话标识符。
    pub id: String,
    /// 标题。
    pub title: String,
    /// 最后更新时间（Unix 毫秒）。
    pub updated_at: u64,
    /// 文本消息数量。
    pub message_count: usize,
}

/// 会话列表保留可读项，同时报告无法枚举的目录或无法载入的文件。
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct SessionList {
    /// 成功读取的会话，排序与 [`SessionStore::list`] 相同。
    pub sessions: Vec<SessionSummary>,
    /// 扫描时遇到的问题；空目录不会产生问题。
    pub issues: Vec<SessionListIssue>,
}

/// 枚举目录项失败时系统不一定提供文件名，此时 `path` 为根目录。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SessionListIssue {
    Directory {
        path: PathBuf,
        message: String,
    },
    File {
        path: PathBuf,
        message: String,
    },
}

/// 会话目录。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SessionStore {
    root: PathBuf,
}

impl SessionStore {
    /// 以指定根目录构造。
    pub fn new(root: impl Into<PathBuf>) -> Self {
        Self {
            root: root.into(),
        }
    }

    /// 默认根目录：系统数据目录下的 `Haloeth/sessions`。
    pub fn default_root() -> PathBuf {
        directories::BaseDirs::new().map_or_else(
            || std::env::temp_dir().join("Haloeth").join("sessions"),
            |dirs| dirs.data_local_dir().join("Haloeth").join("sessions"),
        )
    }

    /// 根目录。
    pub fn root(&self) -> &Path {
        &self.root
    }

    /// 仅接受与应用生成格式一致的会话标识，避免构造目录以外的路径。
    fn path_for(&self, id: &str) -> Result<PathBuf, String> {
        if !Uuid::parse_str(id).is_ok_and(|uuid| uuid.hyphenated().to_string() == id) {
            return Err("会话标识无效".to_owned());
        }
        Ok(self.root.join(format!("{id}.json")))
    }

    /// 创建一个会话并立即写入磁盘。
    pub fn create(
        &self,
        provider: Option<String>,
        model: Option<String>,
    ) -> Result<SessionFile, String> {
        let mut file = SessionFile::new(provider, model);
        self.save(&mut file)?;
        Ok(file)
    }

    /// 读取一个会话。
    pub fn load(&self, id: &str) -> Result<SessionFile, String> {
        Self::read_existing(&self.path_for(id)?, id)?.ok_or_else(|| "会话文件不存在".to_owned())
    }

    /// `None` 只表示目标不存在；已有但不认识的文件不可作为新会话的写入位置。
    fn read_existing(path: &Path, id: &str) -> Result<Option<SessionFile>, String> {
        match fs::symlink_metadata(path) {
            Ok(meta) if !meta.is_file() => return Err("会话路径不是普通文件".to_owned()),
            Ok(_) => {}
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(error) => return Err(format!("读取会话文件信息失败：{error}")),
        }
        let bytes = fs::read(path).map_err(|error| format!("读取会话失败：{error}"))?;
        // 只解码信封，忽略正文形状。外层版本与嵌套上下文版本都通过后，才按 v1 解释同一份字节。
        #[derive(Deserialize)]
        struct Header {
            version: u64,
            #[serde(default)]
            context: Option<ContextHeader>,
        }
        #[derive(Deserialize)]
        struct ContextHeader {
            version: u64,
        }
        let header: Header = serde_json::from_slice(&bytes).map_err(invalid_session)?;
        check_version(header.version)?;
        // 缺省 `context` 按空 v1 快照处理；存在时其版本必须同样是当前支持的版本。
        if let Some(context) = header.context {
            check_context_version(context.version)?;
        }
        let file: SessionFile = serde_json::from_slice(&bytes).map_err(invalid_session)?;
        if file.id != id {
            return Err("会话标识与文件名不一致".to_owned());
        }
        Ok(Some(file))
    }

    /// 保存会话；刷新更新时间并原子替换文件。
    pub fn save(&self, file: &mut SessionFile) -> Result<(), String> {
        check_version(u64::from(file.version))?;
        check_context_version(u64::from(file.context.version))?;
        let path = self.path_for(&file.id)?;
        fs::create_dir_all(&self.root).map_err(|error| format!("创建会话目录失败：{error}"))?;
        let previous = file.updated_at;
        file.updated_at = now_millis().max(previous);
        let result = self.write(file, &path);
        if result.is_err() {
            file.updated_at = previous;
        }
        result
    }

    /// 将序列化后的会话原子替换到已经校验的目标路径。
    fn write(&self, file: &SessionFile, path: &Path) -> Result<(), String> {
        // 内存快照可能早于磁盘文件：替换前重读并复核版本，
        // 只有可读的同 ID、同版本会话才允许被覆盖，更高版本原件保持不变。
        let replace = Self::read_existing(path, &file.id)?.is_some();
        let text =
            serde_json::to_string_pretty(file).map_err(|error| format!("序列化失败：{error}"))?;

        let mut temp = tempfile::NamedTempFile::new_in(&self.root)
            .map_err(|error| format!("创建临时文件失败：{error}"))?;
        temp.write_all(text.as_bytes()).map_err(|error| format!("写入失败：{error}"))?;
        temp.as_file().sync_all().map_err(|error| format!("落盘失败：{error}"))?;
        if replace {
            temp.persist(path)
        } else {
            temp.persist_noclobber(path)
        }
        .map_err(|error| format!("替换会话文件失败：{}", error.error))?;
        Ok(())
    }

    /// 兼容只关心可读会话的调用方，按更新时间倒序。
    pub fn list(&self) -> Vec<SessionSummary> {
        self.list_with_issues().sessions
    }

    /// 独立报告目录和每个 `.json` 的错误，不改动文件、不因单项失败中止列表。
    pub fn list_with_issues(&self) -> SessionList {
        let mut list = SessionList::default();
        let entries = match fs::read_dir(&self.root) {
            Ok(entries) => entries,
            Err(error) => {
                list.issues.push(SessionListIssue::Directory {
                    path: self.root.clone(),
                    message: error.to_string(),
                });
                return list;
            }
        };
        for entry in entries {
            let path = match entry {
                Ok(entry) => entry.path(),
                Err(error) => {
                    list.issues.push(SessionListIssue::Directory {
                        path: self.root.clone(),
                        message: error.to_string(),
                    });
                    continue;
                }
            };
            let Some(name) = path.file_name() else {
                continue;
            };
            if !name.as_encoded_bytes().ends_with(b".json") {
                continue;
            }
            let file = name
                .to_str()
                .and_then(|name| name.strip_suffix(".json"))
                .ok_or_else(|| "会话文件名无效".to_owned())
                .and_then(|id| self.load(id));
            match file {
                Ok(file) => list.sessions.push(SessionSummary {
                    message_count: file.message_count(),
                    id: file.id,
                    title: file.title,
                    updated_at: file.updated_at,
                }),
                Err(message) => list.issues.push(SessionListIssue::File {
                    path,
                    message,
                }),
            }
        }
        list.sessions.sort_by(|left, right| {
            right.updated_at.cmp(&left.updated_at).then_with(|| right.id.cmp(&left.id))
        });
        list
    }

    /// 重命名会话。
    pub fn rename(&self, id: &str, title: &str) -> Result<SessionFile, String> {
        let mut file = self.load(id)?;
        let title = title.trim();
        if !title.is_empty() {
            file.title = title.to_owned();
        }
        self.save(&mut file)?;
        Ok(file)
    }

    /// 仅删除应用可识别的会话；未知版本和损坏的原件留给用户处理。
    pub fn delete(&self, id: &str) -> Result<(), String> {
        self.load(id)?;
        fs::remove_file(self.path_for(id)?).map_err(|error| format!("删除会话失败：{error}"))
    }
}

fn check_version(version: u64) -> Result<(), String> {
    if version == u64::from(SESSION_VERSION) {
        Ok(())
    } else {
        Err(format!("不支持的会话版本 {version}（当前支持 {SESSION_VERSION}）"))
    }
}

/// 嵌套上下文快照独立校验：外层版本一致不代表上下文格式可解释。
fn check_context_version(version: u64) -> Result<(), String> {
    if version == u64::from(CONTEXT_VERSION) {
        Ok(())
    } else {
        Err(format!("不支持的上下文版本 {version}（当前支持 {CONTEXT_VERSION}）"))
    }
}

fn invalid_session(error: serde_json::Error) -> String {
    format!("会话文件损坏（第 {} 行，第 {} 列）", error.line(), error.column())
}

/// 当前时间（Unix 毫秒）。
fn now_millis() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or_default(|duration| duration.as_millis() as u64)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ui::conversation::{ChatRole, TranscriptEntry};

    fn store(name: &str) -> SessionStore {
        let root = std::env::temp_dir().join(format!("haloeth-sessions-{name}"));
        let _ = fs::remove_dir_all(&root);
        SessionStore::new(root)
    }

    #[test]
    fn sessions_round_trip_through_disk() {
        let store = store("round-trip");
        let mut file = store.create(Some("p".into()), Some("m".into())).expect("create");
        file.transcript.push(TranscriptEntry::Text {
            role: ChatRole::User,
            text: "列出当前目录".into(),
        });
        store.save(&mut file).expect("save");

        let loaded = store.load(&file.id).expect("load");

        assert_eq!(loaded.id, file.id);
        assert_eq!(loaded.transcript, file.transcript);
        assert_eq!(loaded.provider.as_deref(), Some("p"));
    }

    #[test]
    fn listing_sorts_by_update_time_descending() {
        let store = store("list");
        let mut older = store.create(None, None).expect("create");
        older.title = "旧".into();
        older.updated_at = 10;
        store.write(&older, &store.path_for(&older.id).unwrap()).expect("save");
        let mut newer = store.create(None, None).expect("create");
        newer.title = "新".into();
        newer.updated_at = 20;
        store.write(&newer, &store.path_for(&newer.id).unwrap()).expect("save");

        let list = store.list();

        assert_eq!(list.len(), 2);
        assert_eq!(list[0].title, "新");
        assert_eq!(list[1].title, "旧");
    }

    #[test]
    fn corrupt_files_are_skipped() {
        let store = store("corrupt");
        fs::create_dir_all(store.root()).expect("root");
        let id = SessionFile::new(None, None).id;
        fs::write(store.path_for(&id).unwrap(), "not json").expect("write");

        assert!(store.list().is_empty());
        assert!(store.load(&id).is_err());
    }

    #[test]
    fn a_future_version_is_reported_before_decoding_the_v1_body() {
        let root = tempfile::tempdir().unwrap();
        let store = SessionStore::new(root.path());
        let mut stale = store.create(None, None).unwrap();
        let path = store.path_for(&stale.id).unwrap();
        // 正文在版本之前，且不是 v1 的字段类型；版本本身甚至不必能放进 v1 的 u32。
        let future = br#"{"transcript":{"events":[]},"version":4294967296}"#;
        fs::write(&path, future).unwrap();
        let reason = store.load(&stale.id).unwrap_err();
        assert!(reason.contains("不支持的会话版本 4294967296"));
        let list = store.list_with_issues();
        assert!(list.sessions.is_empty());
        assert!(
            matches!(list.issues.as_slice(), [SessionListIssue::File { path: failed, message }]
            if failed == &path && message == &reason)
        );
        assert!(store.rename(&stale.id, "不应改名").is_err());
        assert!(store.delete(&stale.id).is_err());
        stale.updated_at = 1;
        for _ in 0..2 {
            assert!(store.save(&mut stale).is_err());
            assert_eq!(stale.updated_at, 1);
            assert_eq!(fs::read(&path).unwrap(), future);
        }
        assert_eq!(fs::read_dir(root.path()).unwrap().count(), 1);
    }

    #[test]
    fn an_unsupported_in_memory_version_can_neither_replace_nor_create() {
        let root = tempfile::tempdir().unwrap();
        let store = SessionStore::new(root.path());
        let mut file = store.create(None, None).unwrap();
        let path = store.path_for(&file.id).unwrap();
        let v1 = fs::read(&path).unwrap();
        file.version = SESSION_VERSION + 1;
        file.updated_at = 1;
        assert!(store.save(&mut file).is_err());
        assert_eq!(fs::read(&path).unwrap(), v1);
        file.id = Uuid::new_v4().to_string();
        assert!(store.save(&mut file).is_err());
        assert_eq!(file.updated_at, 1);
        assert!(!store.path_for(&file.id).unwrap().exists());
    }

    #[test]
    fn listing_keeps_good_sessions_and_reports_each_bad_file() {
        let root = tempfile::tempdir().unwrap();
        let store = SessionStore::new(root.path());
        let good = store.create(None, None).unwrap();
        let mut stale = store.create(None, None).unwrap();
        let broken = store.path_for(&stale.id).unwrap();
        let unreadable = store.path_for(&Uuid::new_v4().to_string()).unwrap();
        let bad_name = root.path().join("not-a-session.json");
        fs::write(&broken, b"{").unwrap();
        fs::create_dir(&unreadable).unwrap();
        fs::write(&bad_name, b"{}").unwrap();
        fs::write(root.path().join("ignore.tmp"), b"unrelated").unwrap();

        let list = store.list_with_issues();
        assert_eq!(list.sessions.len(), 1);
        assert_eq!(list.sessions[0].id, good.id);
        assert_eq!(store.list(), list.sessions);
        assert_eq!(list.issues.len(), 3);
        for failed in [&broken, &unreadable, &bad_name] {
            assert!(
                list.issues.iter().any(|issue| matches!(issue,
                SessionListIssue::File { path, message } if path == failed && !message.is_empty()))
            );
        }
        assert!(store.save(&mut stale).is_err());
        assert_eq!(fs::read(broken).unwrap(), b"{");
    }

    #[test]
    fn an_unreadable_root_is_not_an_empty_directory() {
        let root = tempfile::tempdir().unwrap();
        assert_eq!(SessionStore::new(root.path()).list_with_issues(), SessionList::default());
        let not_a_directory = root.path().join("file");
        fs::write(&not_a_directory, b"keep").unwrap();
        let store = SessionStore::new(&not_a_directory);
        let list = store.list_with_issues();
        assert!(list.sessions.is_empty());
        assert!(matches!(list.issues.as_slice(), [SessionListIssue::Directory { path, message }]
            if path == &not_a_directory && !message.is_empty()));
        assert!(store.list().is_empty());
    }

    #[test]
    fn v1_defaults_and_session_scoped_fields_survive_a_round_trip() {
        let root = tempfile::tempdir().unwrap();
        let store = SessionStore::new(root.path());
        let id = Uuid::new_v4().to_string();
        let minimal = serde_json::json!({
            "version": 1, "id": id, "title": "已有标题", "created_at": 1, "updated_at": 2
        });
        fs::write(store.path_for(&id).unwrap(), minimal.to_string()).unwrap();
        let mut file = store.load(&id).unwrap();
        assert!(file.grants.is_empty() && file.rules.is_empty() && file.features.is_empty());
        assert!(file.usage_by_model.is_empty() && file.transcript.is_empty());
        assert_eq!(file.context, ContextSnapshot::default());
        file.grants.push(DirectoryGrant::new("fixtures", agent::tool::Access::Read));
        file.rules.push(AllowRule {
            tool: "read_file".into(),
            scope: "fixtures".into(),
        });
        file.features.insert("skill:notes".into(), true);
        file.usage = TokenUsage::new(7, 3);
        file.usage_by_model.insert("p/m".into(), TokenUsage::new(7, 3));
        store.save(&mut file).unwrap();
        assert_eq!(file.title, "已有标题");
        assert_eq!(store.load(&id).unwrap(), file);
    }

    #[test]
    fn a_session_must_match_its_file_name() {
        let root = tempfile::tempdir().unwrap();
        let store = SessionStore::new(root.path());
        let file = store.create(None, None).unwrap();
        let other = SessionFile::new(None, None).id;
        fs::rename(store.path_for(&file.id).unwrap(), store.path_for(&other).unwrap()).unwrap();

        assert!(store.load(&other).is_err());
        assert!(store.list().is_empty());
        assert!(store.path_for("not-a-session-id").is_err());
    }

    #[test]
    fn failed_replace_preserves_update_time() {
        let root = tempfile::tempdir().unwrap();
        let store = SessionStore::new(root.path());
        let mut file = SessionFile::new(None, None);
        file.updated_at = 1;
        fs::create_dir(store.path_for(&file.id).unwrap()).unwrap();

        assert!(store.save(&mut file).is_err());
        assert_eq!(file.updated_at, 1);
        assert_eq!(fs::read_dir(root.path()).unwrap().count(), 1);
    }

    #[test]
    fn saving_replaces_the_previous_file() {
        let store = store("replace");
        let mut file = store.create(None, None).expect("create");
        file.title = "第一次".into();
        store.save(&mut file).expect("save");
        file.title = "第二次".into();
        store.save(&mut file).expect("save");

        assert_eq!(store.load(&file.id).expect("load").title, "第二次");
        let entries: Vec<_> =
            fs::read_dir(store.root()).expect("root").filter_map(Result::ok).collect();
        assert_eq!(entries.len(), 1, "不应留下临时文件");
    }

    #[test]
    fn renaming_and_deleting_work() {
        let store = store("rename");
        let file = store.create(None, None).expect("create");

        let renamed = store.rename(&file.id, "新标题").expect("rename");
        assert_eq!(renamed.title, "新标题");
        store.delete(&file.id).expect("delete");
        assert!(store.list().is_empty());
    }

    #[test]
    fn titles_are_suggested_from_the_first_user_message() {
        let mut file = SessionFile::new(None, None);
        file.transcript.push(TranscriptEntry::Text {
            role: ChatRole::User,
            text: "帮我整理一下下载目录里的截图".into(),
        });

        file.suggest_title();

        assert_eq!(file.title, "帮我整理一下下载目录里的截图");
        file.title = "自定义".into();
        file.suggest_title();
        assert_eq!(file.title, "自定义");
    }

    #[test]
    fn message_counts_ignore_activity_rows() {
        let mut file = SessionFile::new(None, None);
        file.transcript.push(TranscriptEntry::Text {
            role: ChatRole::User,
            text: "任务".into(),
        });

        assert_eq!(file.message_count(), 1);
    }

    #[test]
    fn a_missing_context_decodes_as_an_empty_v1_snapshot() {
        let root = tempfile::tempdir().unwrap();
        let store = SessionStore::new(root.path());
        let id = Uuid::new_v4().to_string();
        // 早期 v1 会话没有 `context` 字段；加载时按空快照补齐，不视为损坏。
        let minimal = serde_json::json!({
            "version": 1, "id": id, "title": "旧会话", "created_at": 1, "updated_at": 2
        });
        fs::write(store.path_for(&id).unwrap(), minimal.to_string()).unwrap();

        let file = store.load(&id).unwrap();

        assert_eq!(file.context, ContextSnapshot::default());
        assert_eq!(file.context.version, CONTEXT_VERSION);
        assert!(file.context.is_empty());
    }

    #[test]
    fn an_unknown_context_version_is_rejected_on_load_and_never_rewritten() {
        let root = tempfile::tempdir().unwrap();
        let store = SessionStore::new(root.path());
        let id = Uuid::new_v4().to_string();
        let path = store.path_for(&id).unwrap();
        // 外层仍是 v1，但嵌套上下文版本更高；不应按 v1 解释或覆盖。
        let future = serde_json::json!({
            "version": 1,
            "id": id,
            "title": "更新版",
            "created_at": 1,
            "updated_at": 2,
            "context": { "version": 2, "steps": [] }
        });
        let bytes = future.to_string();
        fs::write(&path, &bytes).unwrap();

        let reason = store.load(&id).unwrap_err();
        assert!(reason.contains("不支持的上下文版本 2"));
        let list = store.list_with_issues();
        assert!(list.sessions.is_empty());
        assert!(
            matches!(list.issues.as_slice(), [SessionListIssue::File { path: failed, message }]
            if failed == &path && message == &reason)
        );
        assert!(store.rename(&id, "不应改名").is_err());
        assert!(store.delete(&id).is_err());

        // 旧内存（同为 v1）保存时必须先重读目标并复核版本，原件字节保持不变。
        let mut stale = SessionFile::new(None, None);
        stale.id = id;
        stale.updated_at = 1;
        assert!(store.save(&mut stale).is_err());
        assert_eq!(stale.updated_at, 1);
        assert_eq!(fs::read(&path).unwrap(), bytes.as_bytes());
        assert_eq!(fs::read_dir(root.path()).unwrap().count(), 1, "不应留下临时文件");
    }

    #[test]
    fn an_unknown_in_memory_context_version_cannot_be_saved() {
        let root = tempfile::tempdir().unwrap();
        let store = SessionStore::new(root.path());
        let mut file = store.create(None, None).unwrap();
        let path = store.path_for(&file.id).unwrap();
        let before = fs::read(&path).unwrap();
        file.context.version = CONTEXT_VERSION + 1;
        file.updated_at = 1;

        assert!(store.save(&mut file).is_err());
        assert_eq!(file.updated_at, 1);
        assert_eq!(fs::read(&path).unwrap(), before);
    }

    #[test]
    fn loading_then_saving_keeps_both_versions() {
        let root = tempfile::tempdir().unwrap();
        let store = SessionStore::new(root.path());
        let mut created = store.create(None, None).unwrap();
        created.context = ContextSnapshot::new(Vec::new());
        store.save(&mut created).unwrap();

        let mut loaded = store.load(&created.id).unwrap();
        assert_eq!(loaded.version, SESSION_VERSION);
        assert_eq!(loaded.context.version, CONTEXT_VERSION);
        loaded.title = "改过".into();
        store.save(&mut loaded).unwrap();

        let reloaded = store.load(&created.id).unwrap();
        assert_eq!(reloaded.version, SESSION_VERSION);
        assert_eq!(reloaded.context.version, CONTEXT_VERSION);
        assert_eq!(reloaded.title, "改过");
    }

    #[test]
    fn an_old_v1_archive_round_trips_without_migration() {
        let root = tempfile::tempdir().unwrap();
        let store = SessionStore::new(root.path());
        let id = Uuid::new_v4().to_string();
        // 旧档只含 v1 必需字段与一条任务步骤，不含后续追加的可选字段。
        let context = ContextSnapshot::new(vec![agent::memory::Step::Task("旧任务".into())]);
        let old = serde_json::json!({
            "version": 1,
            "id": id,
            "title": "旧会话",
            "created_at": 5,
            "updated_at": 6,
            "context": context
        });
        fs::write(store.path_for(&id).unwrap(), old.to_string()).unwrap();

        let mut file = store.load(&id).unwrap();
        assert_eq!(file.version, 1);
        assert_eq!(file.context.version, 1);
        assert_eq!(file.context.steps.len(), 1);
        file.suggest_title();
        store.save(&mut file).unwrap();

        let reloaded = store.load(&id).unwrap();
        assert_eq!(reloaded.version, 1);
        assert_eq!(reloaded.context.version, 1);
        assert_eq!(reloaded.context.steps.len(), 1);
        assert_eq!(reloaded.title, "旧会话");
    }
}
