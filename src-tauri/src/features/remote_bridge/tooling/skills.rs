use super::{ssh, tool_adapter::RemoteToolId, BridgeResult};
use crate::services::local_file;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::{
    collections::{BTreeMap, BTreeSet},
    fs,
    path::{Path, PathBuf},
    sync::{Mutex, OnceLock},
    thread,
    time::{Duration, UNIX_EPOCH},
};

const MAX_SKILLS_PER_TOOL: usize = 64;
const MAX_FILES_PER_SKILL: usize = 256;
const MAX_FILE_BYTES: u64 = 2 * 1024 * 1024;
const MAX_SKILL_BYTES: u64 = 8 * 1024 * 1024;
const MAX_DEPTH: usize = 8;
const MAX_STORE_BYTES: u64 = 32 * 1024;

#[derive(Debug, Clone, Copy, Serialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub enum SkillProjectionState {
    NotSynced,
    Synced,
    LocalChanged,
    Conflict,
    Unavailable,
}

#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct SkillView {
    pub id: String,
    pub tool: RemoteToolId,
    pub name: String,
    pub hash: String,
    pub file_count: usize,
    pub total_size: u64,
    pub state: SkillProjectionState,
    pub enabled: bool,
}

#[derive(Debug, Clone)]
pub struct SkillFile {
    pub local_path: PathBuf,
    pub relative_path: String,
    pub hash: String,
    pub size: u64,
}

#[derive(Debug, Clone)]
pub struct LocalSkill {
    pub view: SkillView,
    pub files: Vec<SkillFile>,
    pub manifest: String,
}

#[derive(Debug, Default, Deserialize, Serialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct ProjectionStore {
    #[serde(default)]
    enabled: Vec<String>,
    #[serde(default)]
    disabled: Vec<String>,
    #[serde(default)]
    projections: Vec<StoredProjection>,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct StoredProjection {
    id: String,
    tool: RemoteToolId,
    name: String,
    hash: String,
    file_count: usize,
    total_size: u64,
}

#[derive(Clone, Default)]
struct RuntimeState {
    target_fingerprint: Option<String>,
    stamps: BTreeMap<String, String>,
    states: BTreeMap<String, SkillProjectionState>,
}

impl RuntimeState {
    fn select_target(&mut self, fingerprint: &str) {
        if self.target_fingerprint.as_deref() != Some(fingerprint) {
            self.target_fingerprint = Some(fingerprint.to_owned());
            self.stamps.clear();
            self.states.clear();
        }
    }

    // A read-only snapshot must not replace the last verified projection state
    // when SSH is temporarily unavailable, or reuse it for another server.
    fn snapshot_state(
        &self,
        fingerprint: Option<&str>,
        id: &str,
        enabled: bool,
    ) -> SkillProjectionState {
        if !enabled {
            return SkillProjectionState::NotSynced;
        }
        let Some(fingerprint) = fingerprint else {
            return SkillProjectionState::Unavailable;
        };
        if self.target_fingerprint.as_deref() != Some(fingerprint) {
            return SkillProjectionState::NotSynced;
        }
        self.states
            .get(id)
            .copied()
            .unwrap_or(SkillProjectionState::NotSynced)
    }

    fn needs_sync(&self, id: &str, stamp: &str) -> bool {
        self.stamps.get(id).map(String::as_str) != Some(stamp)
            || !matches!(
                self.states.get(id),
                Some(SkillProjectionState::Synced | SkillProjectionState::Conflict)
            )
    }
}

static RUNTIME: OnceLock<Mutex<RuntimeState>> = OnceLock::new();
static MONITOR: OnceLock<()> = OnceLock::new();
static OPERATIONS: OnceLock<Mutex<()>> = OnceLock::new();

fn runtime() -> &'static Mutex<RuntimeState> {
    RUNTIME.get_or_init(|| Mutex::new(RuntimeState::default()))
}

fn operations() -> &'static Mutex<()> {
    OPERATIONS.get_or_init(|| Mutex::new(()))
}

fn store_path() -> BridgeResult<PathBuf> {
    dirs::data_local_dir()
        .map(|path| path.join("ProxyEnv").join("remote-skills.json"))
        .ok_or_else(|| "stateUnavailable".into())
}

fn load_store() -> BridgeResult<ProjectionStore> {
    let path = store_path()?;
    let Some(bytes) =
        local_file::safe_read(&path, MAX_STORE_BYTES).map_err(|_| "stateUnavailable")?
    else {
        return Ok(ProjectionStore::default());
    };
    let mut store: ProjectionStore =
        serde_json::from_slice(&bytes).map_err(|_| "stateUnavailable")?;
    if store.enabled.len() > MAX_SKILLS_PER_TOOL * 2 {
        return Err("stateUnavailable".into());
    }
    if store.disabled.len() > MAX_SKILLS_PER_TOOL * 2 {
        return Err("stateUnavailable".into());
    }
    if store.projections.len() > MAX_SKILLS_PER_TOOL * 2 {
        return Err("stateUnavailable".into());
    }
    store.enabled.sort();
    store.enabled.dedup();
    store.disabled.sort();
    store.disabled.dedup();
    if store.enabled.iter().any(|id| parse_id(id).is_err())
        || store.disabled.iter().any(|id| parse_id(id).is_err())
        || store
            .enabled
            .iter()
            .any(|id| store.disabled.binary_search(id).is_ok())
    {
        return Err("stateUnavailable".into());
    }
    for projection in &store.projections {
        let (tool, name) = parse_id(&projection.id)?;
        if tool != projection.tool
            || name != projection.name
            || projection.hash.len() != 64
            || !projection.hash.bytes().all(|byte| byte.is_ascii_hexdigit())
            || projection.file_count > MAX_FILES_PER_SKILL
            || projection.total_size > MAX_SKILL_BYTES
        {
            return Err("stateUnavailable".into());
        }
    }
    Ok(store)
}

fn persist_store(store: &ProjectionStore) -> BridgeResult<()> {
    let path = store_path()?;
    fs::create_dir_all(path.parent().ok_or("stateUnavailable")?).map_err(|_| "stateUnavailable")?;
    let bytes = serde_json::to_vec_pretty(store).map_err(|_| "stateUnavailable")?;
    local_file::atomic_write(&path, &bytes, "remote-skills").map_err(|_| "stateUnavailable".into())
}

fn parse_id(id: &str) -> BridgeResult<(RemoteToolId, &str)> {
    let (tool, name) = id.split_once('|').ok_or("invalidRequest")?;
    let tool = match tool {
        "codex" => RemoteToolId::Codex,
        "claude" => RemoteToolId::Claude,
        _ => return Err("invalidRequest".into()),
    };
    if !safe_component(name) {
        return Err("invalidRequest".into());
    }
    Ok((tool, name))
}

fn connected_target() -> BridgeResult<(String, String)> {
    let mut state = super::lock()?;
    super::refresh(&mut state);
    // Skill transport needs SSH, not either optional forwarding capability.
    if state.child.is_none() {
        return Err("bridgeUnavailable".into());
    }
    let id = state
        .summary
        .target
        .as_ref()
        .map(|target| target.id.clone())
        .ok_or("bridgeUnavailable")?;
    let fingerprint = state.target_fingerprint.clone().ok_or("sshConfigChanged")?;
    Ok((id, fingerprint))
}

fn safe_component(value: &str) -> bool {
    !value.is_empty()
        && value.len() <= 96
        && value != "."
        && value != ".."
        && value
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'.' | b'_' | b'-'))
        && !value.starts_with(".proxyenv-")
}

fn projectable_skill_name(tool: RemoteToolId, value: &str) -> bool {
    safe_component(value) && !(tool == RemoteToolId::Codex && value == ".system")
}

fn root(tool: RemoteToolId) -> BridgeResult<PathBuf> {
    let home = dirs::home_dir().ok_or("stateUnavailable")?;
    let configured = match tool {
        RemoteToolId::Codex => std::env::var_os("CODEX_HOME")
            .map(PathBuf::from)
            .unwrap_or_else(|| home.join(".codex")),
        RemoteToolId::Claude => std::env::var_os("CLAUDE_CONFIG_DIR")
            .map(PathBuf::from)
            .unwrap_or_else(|| home.join(".claude")),
    };
    if !configured.is_absolute() || !configured.starts_with(&home) {
        return Err("customHome".into());
    }
    Ok(configured.join("skills"))
}

fn cc_switch_root() -> BridgeResult<PathBuf> {
    dirs::home_dir()
        .map(|home| home.join(".cc-switch").join("skills"))
        .ok_or_else(|| "stateUnavailable".into())
}

fn is_link_or_reparse(metadata: &fs::Metadata) -> bool {
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x0400;
        metadata.file_type().is_symlink()
            || metadata.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0
    }
    #[cfg(not(windows))]
    {
        metadata.file_type().is_symlink()
    }
}

fn is_direct_cc_switch_target(link: &Path, target: &Path, managed_root: &Path) -> bool {
    target.parent() == Some(managed_root) && target.file_name() == link.file_name()
}

fn cc_switch_skill_target(link: &Path, managed_root: &Path) -> BridgeResult<Option<PathBuf>> {
    let metadata = match fs::symlink_metadata(link) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(_) => return Err("localSkillUnsafe".into()),
    };
    if !is_link_or_reparse(&metadata) {
        return Ok(None);
    }
    let managed_root = match fs::canonicalize(managed_root) {
        Ok(root) => root,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(_) => return Err("localSkillUnsafe".into()),
    };
    let target = match fs::canonicalize(link) {
        Ok(target) => target,
        Err(_) => return Ok(None),
    };
    if !is_direct_cc_switch_target(link, &target, &managed_root) {
        return Ok(None);
    }
    let metadata = fs::symlink_metadata(&target).map_err(|_| "localSkillUnsafe")?;
    if !metadata.is_dir() || is_link_or_reparse(&metadata) {
        return Ok(None);
    }
    Ok(Some(target))
}

fn collect_files(
    skill_root: &Path,
    directory: &Path,
    depth: usize,
    files: &mut Vec<SkillFile>,
    total_size: &mut u64,
) -> BridgeResult<()> {
    if depth > MAX_DEPTH {
        return Err("localSkillUnsafe".into());
    }
    let metadata = fs::symlink_metadata(directory).map_err(|_| "localSkillUnsafe")?;
    if !metadata.is_dir() || is_link_or_reparse(&metadata) {
        return Err("localSkillUnsafe".into());
    }
    let mut entries = fs::read_dir(directory)
        .map_err(|_| "localSkillUnsafe")?
        .collect::<Result<Vec<_>, _>>()
        .map_err(|_| "localSkillUnsafe")?;
    entries.sort_by_key(|entry| entry.file_name());
    for entry in entries {
        let file_name = entry.file_name();
        let file_name = file_name.to_str().ok_or("localSkillUnsafe")?;
        if !safe_component(file_name) {
            return Err("localSkillUnsafe".into());
        }
        let path = entry.path();
        let metadata = fs::symlink_metadata(&path).map_err(|_| "localSkillUnsafe")?;
        if is_link_or_reparse(&metadata) {
            return Err("localSkillUnsafe".into());
        }
        if metadata.is_dir() {
            collect_files(skill_root, &path, depth + 1, files, total_size)?;
            continue;
        }
        if !metadata.is_file() || metadata.len() > MAX_FILE_BYTES {
            return Err("localSkillUnsafe".into());
        }
        if files.len() >= MAX_FILES_PER_SKILL {
            return Err("localSkillUnsafe".into());
        }
        *total_size = total_size
            .checked_add(metadata.len())
            .filter(|size| *size <= MAX_SKILL_BYTES)
            .ok_or("localSkillUnsafe")?;
        let bytes = fs::read(&path).map_err(|_| "localSkillUnsafe")?;
        if bytes.len() as u64 != metadata.len() {
            return Err("localSkillChanged".into());
        }
        let relative = path
            .strip_prefix(skill_root)
            .map_err(|_| "localSkillUnsafe")?;
        let components = relative
            .iter()
            .map(|component| {
                component
                    .to_str()
                    .ok_or_else(|| "localSkillUnsafe".to_owned())
            })
            .collect::<BridgeResult<Vec<_>>>()?;
        if components.is_empty()
            || components
                .iter()
                .any(|component| !safe_component(component))
        {
            return Err("localSkillUnsafe".into());
        }
        let relative_path = components.join("/");
        files.push(SkillFile {
            local_path: path,
            relative_path,
            hash: hex::encode(Sha256::digest(&bytes)),
            size: metadata.len(),
        });
    }
    Ok(())
}

fn inspect(tool: RemoteToolId, skill_root: &Path) -> BridgeResult<LocalSkill> {
    let name = skill_root
        .file_name()
        .and_then(|name| name.to_str())
        .filter(|name| safe_component(name))
        .ok_or("localSkillUnsafe")?
        .to_owned();
    let mut files = Vec::new();
    let mut total_size = 0;
    collect_files(skill_root, skill_root, 0, &mut files, &mut total_size)?;
    if !files.iter().any(|file| file.relative_path == "SKILL.md") {
        return Err("localSkillUnsafe".into());
    }
    files.sort_by(|left, right| left.relative_path.cmp(&right.relative_path));
    let manifest = files
        .iter()
        .map(|file| format!("{}  {}", file.hash, file.relative_path))
        .collect::<Vec<_>>()
        .join("\n")
        + "\n";
    let mut digest = Sha256::new();
    for file in &files {
        digest.update(file.relative_path.as_bytes());
        digest.update([0]);
        digest.update(file.hash.as_bytes());
        digest.update([0]);
        digest.update(file.size.to_le_bytes());
    }
    let hash = hex::encode(digest.finalize());
    Ok(LocalSkill {
        view: SkillView {
            id: format!("{}|{name}", tool.as_str()),
            tool,
            name,
            hash,
            file_count: files.len(),
            total_size,
            state: SkillProjectionState::NotSynced,
            enabled: false,
        },
        files,
        manifest,
    })
}

fn collect_local_skills(
    tool: RemoteToolId,
    root: &Path,
    managed_root: &Path,
    result: &mut Vec<LocalSkill>,
) -> BridgeResult<()> {
    // Claude does not always have a local Skills directory. Absence means
    // "nothing to project" and must not create ~/.claude/skills as a side effect.
    if !root.exists() {
        return Ok(());
    }
    let metadata = fs::symlink_metadata(root).map_err(|_| "localSkillUnsafe")?;
    if !metadata.is_dir() || is_link_or_reparse(&metadata) {
        return Err("localSkillUnsafe".into());
    }
    let mut entries = fs::read_dir(root)
        .map_err(|_| "localSkillUnsafe")?
        .collect::<Result<Vec<_>, _>>()
        .map_err(|_| "localSkillUnsafe")?;
    entries.sort_by_key(|entry| entry.file_name());
    let mut count = 0;
    for entry in entries {
        let name = entry.file_name();
        let Some(name) = name.to_str() else {
            continue;
        };
        if !projectable_skill_name(tool, name) {
            continue;
        }
        let Some(target) = cc_switch_skill_target(&entry.path(), managed_root)? else {
            continue;
        };
        count += 1;
        if count > MAX_SKILLS_PER_TOOL {
            return Err("localSkillUnsafe".into());
        }
        result.push(inspect(tool, &target)?);
    }
    Ok(())
}

pub fn local_skills() -> BridgeResult<Vec<LocalSkill>> {
    let mut result = Vec::new();
    let managed_root = cc_switch_root()?;
    for tool in [RemoteToolId::Codex, RemoteToolId::Claude] {
        collect_local_skills(tool, &root(tool)?, &managed_root, &mut result)?;
    }
    Ok(result)
}

pub fn by_id(id: &str) -> BridgeResult<LocalSkill> {
    local_skills()?
        .into_iter()
        .find(|skill| skill.view.id == id)
        .ok_or_else(|| "localSkillMissing".into())
}

fn directories(skill: &LocalSkill) -> String {
    let mut directories = BTreeSet::new();
    for file in &skill.files {
        let mut components = file.relative_path.split('/').collect::<Vec<_>>();
        components.pop();
        while !components.is_empty() {
            directories.insert(components.join("/"));
            components.pop();
        }
    }
    if directories.is_empty() {
        String::new()
    } else {
        directories.into_iter().collect::<Vec<_>>().join("\n") + "\n"
    }
}

fn request(skill: &LocalSkill, operation: &str) -> serde_json::Value {
    serde_json::json!({
        "operation": operation,
        "tool": skill.view.tool.as_str(),
        "skillName": skill.view.name,
        "skillHash": skill.view.hash,
        "fileCount": skill.view.file_count,
        "totalSize": skill.view.total_size,
        "manifestBase64": super::base64(&skill.manifest),
        "directoriesBase64": super::base64(&directories(skill)),
    })
}

fn stored_request(projection: &StoredProjection, operation: &str) -> serde_json::Value {
    serde_json::json!({
        "operation": operation,
        "tool": projection.tool.as_str(),
        "skillName": projection.name,
        "skillHash": projection.hash,
        "fileCount": projection.file_count,
        "totalSize": projection.total_size,
    })
}

fn stored(skill: &LocalSkill) -> StoredProjection {
    StoredProjection {
        id: skill.view.id.clone(),
        tool: skill.view.tool,
        name: skill.view.name.clone(),
        hash: skill.view.hash.clone(),
        file_count: skill.view.file_count,
        total_size: skill.view.total_size,
    }
}

fn update_stored_projection(skill: &LocalSkill) -> BridgeResult<()> {
    let mut store = load_store()?;
    if !store.enabled.contains(&skill.view.id) {
        return Ok(());
    }
    store
        .projections
        .retain(|projection| projection.id != skill.view.id);
    store.projections.push(stored(skill));
    store
        .projections
        .sort_by(|left, right| left.id.cmp(&right.id));
    persist_store(&store)
}

fn state_from(value: &serde_json::Value) -> BridgeResult<SkillProjectionState> {
    match value["state"].as_str() {
        Some("notSynced") => Ok(SkillProjectionState::NotSynced),
        Some("synced") => Ok(SkillProjectionState::Synced),
        Some("localChanged") => Ok(SkillProjectionState::LocalChanged),
        Some("conflict") => Ok(SkillProjectionState::Conflict),
        _ => Err("remoteFailed".into()),
    }
}

fn remember(fingerprint: &str, id: &str, stamp: Option<String>, state: SkillProjectionState) {
    if let Ok(mut runtime) = runtime().lock() {
        if runtime.target_fingerprint.as_deref() != Some(fingerprint) {
            return;
        }
        if let Some(stamp) = stamp {
            runtime.stamps.insert(id.to_owned(), stamp);
        }
        runtime.states.insert(id.to_owned(), state);
    }
}

fn forget_stamp(fingerprint: &str, id: &str, state: SkillProjectionState) {
    if let Ok(mut runtime) = runtime().lock() {
        if runtime.target_fingerprint.as_deref() != Some(fingerprint) {
            return;
        }
        runtime.stamps.remove(id);
        runtime.states.insert(id.to_owned(), state);
    }
}

fn project(target: &ssh::BoundTarget, skill: &LocalSkill) -> BridgeResult<()> {
    let _operation = operations().lock().map_err(|_| "stateUnavailable")?;
    // Recover an existing verified copy after a transient SSH error without
    // uploading it again. A foreign or modified copy still fails closed.
    match state_from(&ssh::skill_remote(target, &request(skill, "status"))?)? {
        SkillProjectionState::Synced => return Ok(()),
        SkillProjectionState::Conflict => return Err("skillConflict".into()),
        _ => {}
    }
    let stage = ssh::prepare_skill_upload(target, request(skill, "prepare"))?;
    let upload = (|| {
        for file in &skill.files {
            ssh::skill_upload(&stage, &file.local_path, &file.relative_path)?;
        }
        let value = ssh::finish_skill_upload(&stage, ssh::SkillStageFinish::Apply)?;
        if state_from(&value)? != SkillProjectionState::Synced {
            return Err("skillVerifyFailed".into());
        }
        Ok(())
    })();
    if upload.is_err() {
        let _ = ssh::finish_skill_upload(&stage, ssh::SkillStageFinish::Cleanup);
    }
    upload
}

pub fn views() -> BridgeResult<Vec<SkillView>> {
    let store = load_store()?;
    let enabled = store.enabled.iter().cloned().collect::<BTreeSet<_>>();
    let disabled = store.disabled.iter().cloned().collect::<BTreeSet<_>>();
    let fingerprint = connected_target().ok().map(|(_, fingerprint)| fingerprint);
    let remembered = runtime().lock().map_err(|_| "stateUnavailable")?.clone();
    let mut views = Vec::new();
    for mut skill in local_skills()? {
        // A CC Switch link is an enabled source by default. `disabled` records
        // only an explicit per-agent remote opt-out.
        skill.view.enabled = !disabled.contains(&skill.view.id);
        skill.view.state =
            remembered.snapshot_state(fingerprint.as_deref(), &skill.view.id, skill.view.enabled);
        views.push(skill.view);
    }
    let visible = views
        .iter()
        .map(|view| view.id.clone())
        .collect::<BTreeSet<_>>();
    for projection in store
        .projections
        .into_iter()
        .filter(|projection| enabled.contains(&projection.id) && !visible.contains(&projection.id))
    {
        let state = remembered.snapshot_state(fingerprint.as_deref(), &projection.id, true);
        views.push(SkillView {
            id: projection.id,
            tool: projection.tool,
            name: projection.name,
            hash: projection.hash,
            file_count: projection.file_count,
            total_size: projection.total_size,
            state,
            enabled: true,
        });
    }
    Ok(views)
}

pub fn enable(id: String) -> BridgeResult<SkillView> {
    let (target, fingerprint, permit) = {
        let mut state = super::lock()?;
        super::refresh(&mut state);
        if state.child.is_none() {
            return Err("bridgeUnavailable".into());
        }
        let target = state
            .summary
            .target
            .as_ref()
            .map(|t| t.id.clone())
            .ok_or("bridgeUnavailable")?;
        let fingerprint = state.target_fingerprint.clone().ok_or("sshConfigChanged")?;
        let permit = super::acquire_active_write_permit_locked(
            &state,
            super::session_ops::SessionOpKind::SkillEnable,
        )?;
        (target, fingerprint, permit)
    };
    permit.check_active()?;
    enable_on_target(id, &target, &fingerprint, Some(&permit))
}

fn enable_on_target(
    id: String,
    target: &str,
    fingerprint: &str,
    permit: Option<&super::session_ops::SessionWritePermit>,
) -> BridgeResult<SkillView> {
    if let Some(permit) = permit {
        permit.check_active()?;
    }
    let skill = by_id(&id)?;
    let binding = ssh::BoundTarget::capture_connected(target, fingerprint)?;
    runtime()
        .lock()
        .map_err(|_| "stateUnavailable")?
        .select_target(fingerprint);
    // DF-A (R03 / F01 / F02): Record pre-write snapshot & intent BEFORE projecting remote skill files.
    let rec_now = super::recovery_now_secs();
    let (rec_platform, rec_account, rec_gen) = super::lock()
        .map(|s| {
            (
                s.resolved_target_platform(),
                s.summary
                    .target
                    .as_ref()
                    .and_then(|t| t.user.clone())
                    .unwrap_or_default(),
                s.connection_generation,
            )
        })
        .unwrap_or((
            super::recovery::TargetPlatformKind::Unknown,
            String::new(),
            0,
        ));
    let rec_resource_id = format!("skill:{}", skill.view.id);
    let rec_scope = format!("{}:{}", skill.view.tool.as_str(), skill.view.name);
    let rec_written = format!("projected:{}:{}", skill.view.file_count, skill.view.hash);
    let rec_journal = super::recovery::RecoveryJournal::open_default()?;
    rec_journal.record_intent(
        target,
        fingerprint,
        &rec_account,
        rec_platform,
        &format!("skill-enable-{rec_gen}"),
        rec_gen,
        &rec_resource_id,
        super::recovery::ManagedResourceKind::ProjectedSkill,
        &rec_scope,
        super::recovery::OriginalValue::Absent,
        &rec_written,
        super::recovery::ResourceOwnership::ManagedBySession,
        Vec::new(),
        true,
        super::recovery::UndoAction::RemoveCreated,
        Some(skill.view.tool.as_str().to_owned()),
        None,
        rec_now,
    )?;
    if let Some(permit) = permit {
        permit.check_active()?;
    }
    project(&binding, &skill)?;
    let mut store = load_store()?;
    if !store.enabled.contains(&id) {
        store.enabled.push(id.clone());
        store.enabled.sort();
    }
    store.disabled.retain(|disabled| disabled != &id);
    store.projections.retain(|projection| projection.id != id);
    store.projections.push(stored(&skill));
    store
        .projections
        .sort_by(|left, right| left.id.cmp(&right.id));
    if let Err(code) = persist_store(&store) {
        let _ = ssh::skill_remote(&binding, &request(&skill, "remove"));
        return Err(code);
    }
    remember(
        fingerprint,
        &id,
        metadata_stamp(&skill).ok(),
        SkillProjectionState::Synced,
    );
    let applied_now = super::recovery_now_secs();
    let _updated_record = rec_journal.mark_applied(
        target,
        rec_platform,
        &rec_resource_id,
        &rec_written,
        applied_now,
    )?;
    if let Ok(profile) = rec_journal.load_profile(target, rec_platform, applied_now) {
        super::record_verified_session_observation(
            target,
            fingerprint,
            &rec_account,
            rec_platform,
            rec_gen,
            profile.revision,
            &rec_resource_id,
            Some(rec_written),
            true,
            applied_now,
        );
    }
    let mut view = skill.view;
    view.enabled = true;
    view.state = SkillProjectionState::Synced;
    Ok(view)
}

pub fn disable(id: String) -> BridgeResult<SkillView> {
    let (target, fingerprint, permit) = {
        let mut state = super::lock()?;
        super::refresh(&mut state);
        if state.child.is_none() {
            return Err("bridgeUnavailable".into());
        }
        let target = state
            .summary
            .target
            .as_ref()
            .map(|t| t.id.clone())
            .ok_or("bridgeUnavailable")?;
        let fingerprint = state.target_fingerprint.clone().ok_or("sshConfigChanged")?;
        let permit = super::acquire_active_write_permit_locked(
            &state,
            super::session_ops::SessionOpKind::SkillDisable,
        )?;
        (target, fingerprint, permit)
    };
    permit.check_active()?;
    remove_projection(id, true, &target, &fingerprint)
}

/// Live read-only inspection of a projected Skill on a verified target for the
/// unified `LiveRecoveryAdapter` (DF-B R02 / F16). Never mutates files.
pub(in crate::features::remote_bridge) fn inspect_projected_skill_live(
    target: &str,
    fingerprint: &str,
    skill_id: &str,
) -> BridgeResult<SkillProjectionState> {
    let store = load_store()?;
    let local = by_id(skill_id).ok();
    let projection = store
        .projections
        .iter()
        .find(|p| p.id == skill_id)
        .cloned()
        .or_else(|| local.as_ref().map(stored))
        .ok_or("localSkillMissing")?;
    let binding = ssh::BoundTarget::capture_connected(target, fingerprint)?;
    let value = ssh::skill_remote(&binding, &stored_request(&projection, "status"))?;
    state_from(&value)
}

/// Live removal of a managed projected Skill copy on a verified target (DF-B R02 / F16).
pub(in crate::features::remote_bridge) fn remove_projected_skill_live(
    target: &str,
    fingerprint: &str,
    skill_id: &str,
) -> BridgeResult<()> {
    let _ = remove_projection(skill_id.to_owned(), false, target, fingerprint)?;
    Ok(())
}

fn remove_projection(
    id: String,
    remember_disabled: bool,
    target: &str,
    fingerprint: &str,
) -> BridgeResult<SkillView> {
    let mut store = load_store()?;
    let local = by_id(&id).ok();
    let projection = store
        .projections
        .iter()
        .find(|projection| projection.id == id)
        .cloned()
        .or_else(|| local.as_ref().map(stored))
        .ok_or("localSkillMissing")?;
    let _operation = operations().lock().map_err(|_| "stateUnavailable")?;
    let binding = ssh::BoundTarget::capture_connected(target, fingerprint)?;
    let value = ssh::skill_remote(&binding, &stored_request(&projection, "remove"))?;
    if state_from(&value)? != SkillProjectionState::NotSynced {
        return Err("remoteFailed".into());
    }
    store.enabled.retain(|enabled| enabled != &id);
    store.projections.retain(|stored| stored.id != id);
    store.disabled.retain(|disabled| disabled != &id);
    if remember_disabled && local.is_some() {
        store.disabled.push(id.clone());
        store.disabled.sort();
    }
    persist_store(&store)?;
    forget_stamp(fingerprint, &id, SkillProjectionState::NotSynced);
    if let Ok(rec_journal) = super::recovery::RecoveryJournal::open_default() {
        let rec_platform = super::lock()
            .map(|s| s.resolved_target_platform())
            .unwrap_or(super::recovery::TargetPlatformKind::Unknown);
        let _ = rec_journal.mark_restored(
            target,
            rec_platform,
            &format!("skill:{id}"),
            super::recovery_now_secs(),
        );
    }
    let mut view = local.map(|skill| skill.view).unwrap_or(SkillView {
        id: projection.id,
        tool: projection.tool,
        name: projection.name,
        hash: projection.hash,
        file_count: projection.file_count,
        total_size: projection.total_size,
        state: SkillProjectionState::NotSynced,
        enabled: false,
    });
    view.enabled = false;
    view.state = SkillProjectionState::NotSynced;
    Ok(view)
}

type SkillMetadata = (String, u64, Duration);

fn hash_metadata(mut entries: Vec<SkillMetadata>) -> String {
    entries.sort_by(|left, right| left.0.cmp(&right.0));
    let mut digest = Sha256::new();
    for (relative, size, modified) in entries {
        digest.update(relative.as_bytes());
        digest.update(size.to_le_bytes());
        digest.update(modified.as_secs().to_le_bytes());
        digest.update(modified.subsec_nanos().to_le_bytes());
    }
    hex::encode(digest.finalize())
}

fn metadata_stamp(skill: &LocalSkill) -> BridgeResult<String> {
    let mut entries = Vec::new();
    for file in &skill.files {
        let metadata = fs::symlink_metadata(&file.local_path).map_err(|_| "localSkillChanged")?;
        if !metadata.is_file() || is_link_or_reparse(&metadata) {
            return Err("localSkillUnsafe".into());
        }
        let modified = metadata
            .modified()
            .map_err(|_| "localSkillChanged")?
            .duration_since(UNIX_EPOCH)
            .map_err(|_| "localSkillChanged")?;
        entries.push((file.relative_path.clone(), metadata.len(), modified));
    }
    Ok(hash_metadata(entries))
}

fn metadata_stamp_directory(
    skill_root: &Path,
    directory: &Path,
    depth: usize,
    files: &mut Vec<SkillMetadata>,
    file_count: &mut usize,
    total_size: &mut u64,
) -> BridgeResult<()> {
    if depth > MAX_DEPTH {
        return Err("localSkillUnsafe".into());
    }
    let metadata = fs::symlink_metadata(directory).map_err(|_| "localSkillChanged")?;
    if !metadata.is_dir() || is_link_or_reparse(&metadata) {
        return Err("localSkillUnsafe".into());
    }
    let mut entries = fs::read_dir(directory)
        .map_err(|_| "localSkillChanged")?
        .collect::<Result<Vec<_>, _>>()
        .map_err(|_| "localSkillChanged")?;
    entries.sort_by_key(|entry| entry.file_name());
    for entry in entries {
        let name = entry.file_name();
        let name = name.to_str().ok_or("localSkillUnsafe")?;
        if !safe_component(name) {
            return Err("localSkillUnsafe".into());
        }
        let path = entry.path();
        let metadata = fs::symlink_metadata(&path).map_err(|_| "localSkillChanged")?;
        if is_link_or_reparse(&metadata) {
            return Err("localSkillUnsafe".into());
        }
        if metadata.is_dir() {
            metadata_stamp_directory(skill_root, &path, depth + 1, files, file_count, total_size)?;
            continue;
        }
        if !metadata.is_file() || metadata.len() > MAX_FILE_BYTES {
            return Err("localSkillUnsafe".into());
        }
        *file_count += 1;
        if *file_count > MAX_FILES_PER_SKILL {
            return Err("localSkillUnsafe".into());
        }
        *total_size = total_size
            .checked_add(metadata.len())
            .filter(|size| *size <= MAX_SKILL_BYTES)
            .ok_or("localSkillUnsafe")?;
        let relative = path
            .strip_prefix(skill_root)
            .map_err(|_| "localSkillUnsafe")?
            .to_string_lossy()
            .replace('\\', "/");
        let modified = metadata
            .modified()
            .map_err(|_| "localSkillChanged")?
            .duration_since(UNIX_EPOCH)
            .map_err(|_| "localSkillChanged")?;
        files.push((relative, metadata.len(), modified));
    }
    Ok(())
}

fn metadata_stamp_id(id: &str) -> BridgeResult<String> {
    let (tool, name) = parse_id(id)?;
    let skill_root = cc_switch_skill_target(&root(tool)?.join(name), &cc_switch_root()?)?
        .ok_or("localSkillMissing")?;
    let mut files = Vec::new();
    let mut file_count = 0;
    let mut total_size = 0;
    metadata_stamp_directory(
        &skill_root,
        &skill_root,
        0,
        &mut files,
        &mut file_count,
        &mut total_size,
    )?;
    if file_count == 0 || !skill_root.join("SKILL.md").is_file() {
        return Err("localSkillUnsafe".into());
    }
    Ok(hash_metadata(files))
}

fn monitor_once() -> BridgeResult<()> {
    let (target, fingerprint) = connected_target()?;
    runtime()
        .lock()
        .map_err(|_| "stateUnavailable")?
        .select_target(&fingerprint);
    let local = local_skills()?;
    let local_ids = local
        .iter()
        .map(|skill| skill.view.id.clone())
        .collect::<BTreeSet<_>>();
    let initial_store = load_store()?;
    let missing = initial_store
        .enabled
        .iter()
        .filter(|id| !local_ids.contains(*id))
        .cloned()
        .collect::<Vec<_>>();
    let stale_disabled = initial_store
        .disabled
        .iter()
        .filter(|id| !local_ids.contains(*id))
        .cloned()
        .collect::<Vec<_>>();
    if !missing.is_empty() || !stale_disabled.is_empty() {
        // CC Switch can replace links while updating its selection. Recheck
        // after a short debounce before removing a verified remote projection.
        thread::sleep(Duration::from_millis(500));
        let current_ids = local_skills()?
            .into_iter()
            .map(|skill| skill.view.id)
            .collect::<BTreeSet<_>>();
        for id in missing.into_iter().filter(|id| !current_ids.contains(id)) {
            let permit = {
                let state = super::lock()?;
                if state.child.is_none()
                    || state.summary.target.as_ref().map(|t| t.id.as_str()) != Some(target.as_str())
                    || state.target_fingerprint.as_deref() != Some(fingerprint.as_str())
                {
                    return Ok(());
                }
                super::acquire_active_write_permit_locked(
                    &state,
                    super::session_ops::SessionOpKind::SkillDisable,
                )?
            };
            if permit.check_active().is_err() {
                return Ok(());
            }
            match remove_projection(id.clone(), false, &target, &fingerprint) {
                Ok(_) => {}
                Err(code) => remember(
                    &fingerprint,
                    &id,
                    None,
                    if code == "skillConflict" {
                        SkillProjectionState::Conflict
                    } else {
                        SkillProjectionState::Unavailable
                    },
                ),
            }
        }
        let stale_disabled = stale_disabled
            .into_iter()
            .filter(|id| !current_ids.contains(id))
            .collect::<BTreeSet<_>>();
        if !stale_disabled.is_empty() {
            let mut store = load_store()?;
            store.disabled.retain(|id| !stale_disabled.contains(id));
            persist_store(&store)?;
        }
    }
    let store = load_store()?;
    let disabled = store.disabled.iter().cloned().collect::<BTreeSet<_>>();
    let mut enabled = store.enabled.iter().cloned().collect::<BTreeSet<_>>();
    let mut just_projected = BTreeSet::new();
    for skill in &local {
        let id = &skill.view.id;
        if disabled.contains(id) || enabled.contains(id) {
            continue;
        }
        let stamp = metadata_stamp(skill)?;
        let needs_sync = runtime()
            .lock()
            .map_err(|_| "stateUnavailable")?
            .needs_sync(id, &stamp);
        if !needs_sync {
            continue;
        }
        let permit = {
            let state = super::lock()?;
            if state.child.is_none()
                || state.summary.target.as_ref().map(|t| t.id.as_str()) != Some(target.as_str())
                || state.target_fingerprint.as_deref() != Some(fingerprint.as_str())
            {
                return Ok(());
            }
            super::acquire_active_write_permit_locked(
                &state,
                super::session_ops::SessionOpKind::SkillEnable,
            )?
        };
        match enable_on_target(id.clone(), &target, &fingerprint, Some(&permit)) {
            Ok(_) => {
                enabled.insert(id.clone());
                just_projected.insert(id.clone());
            }
            Err(code) => remember(
                &fingerprint,
                id,
                Some(stamp),
                if code == "skillConflict" {
                    SkillProjectionState::Conflict
                } else {
                    SkillProjectionState::Unavailable
                },
            ),
        }
    }
    let mut changed = Vec::new();
    for id in enabled {
        if just_projected.contains(&id) {
            continue;
        }
        let stamp = match metadata_stamp_id(&id) {
            Ok(stamp) => stamp,
            Err(_) => {
                remember(&fingerprint, &id, None, SkillProjectionState::Unavailable);
                continue;
            }
        };
        let needs_sync = runtime()
            .lock()
            .map_err(|_| "stateUnavailable")?
            .needs_sync(&id, &stamp);
        if needs_sync {
            changed.push((id, stamp));
        }
    }
    if changed.is_empty() {
        return Ok(());
    }
    thread::sleep(Duration::from_millis(500));
    for (id, old_stamp) in changed {
        let current_stamp = match metadata_stamp_id(&id) {
            Ok(stamp) => stamp,
            Err(_) => {
                remember(&fingerprint, &id, None, SkillProjectionState::Unavailable);
                continue;
            }
        };
        if current_stamp != old_stamp {
            remember(&fingerprint, &id, None, SkillProjectionState::LocalChanged);
        }
        let skill = match by_id(&id) {
            Ok(skill) => skill,
            Err(_) => {
                remember(&fingerprint, &id, None, SkillProjectionState::Unavailable);
                continue;
            }
        };
        let permit = {
            let state = super::lock()?;
            if state.child.is_none()
                || state.summary.target.as_ref().map(|t| t.id.as_str()) != Some(target.as_str())
                || state.target_fingerprint.as_deref() != Some(fingerprint.as_str())
            {
                return Ok(());
            }
            super::acquire_active_write_permit_locked(
                &state,
                super::session_ops::SessionOpKind::SkillEnable,
            )?
        };
        if permit.check_active().is_err() {
            return Ok(());
        }
        let result = ssh::BoundTarget::capture_connected(&target, &fingerprint)
            .and_then(|binding| project(&binding, &skill));
        match result {
            Ok(()) => {
                let _ = update_stored_projection(&skill);
                remember(
                    &fingerprint,
                    &id,
                    Some(current_stamp),
                    SkillProjectionState::Synced,
                );
            }
            Err(code) => remember(
                &fingerprint,
                &id,
                None,
                if code == "skillConflict" {
                    SkillProjectionState::Conflict
                } else {
                    SkillProjectionState::Unavailable
                },
            ),
        }
    }
    Ok(())
}

pub fn start_monitor() {
    if super::is_stopping() || MONITOR.set(()).is_err() {
        return;
    }
    thread::spawn(|| {
        while super::wait_for_monitor_tick(thread::sleep) {
            let Ok(_operation) = crate::desktop::updates::bridge_operation() else {
                continue;
            };
            if monitor_once().is_err() {
                if let Ok(mut runtime) = runtime().lock() {
                    runtime.target_fingerprint = None;
                    runtime.stamps.clear();
                }
            }
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn skill_snapshots_do_not_poison_verified_states_during_transient_disconnects() {
        let id = "codex|test";
        let mut runtime = RuntimeState::default();
        runtime.select_target("server-a");
        runtime
            .states
            .insert(id.into(), SkillProjectionState::Synced);
        runtime.stamps.insert(id.into(), "unchanged".into());
        assert_eq!(
            runtime.snapshot_state(None, id, true),
            SkillProjectionState::Unavailable
        );
        assert_eq!(
            runtime.snapshot_state(Some("server-a"), id, true),
            SkillProjectionState::Synced
        );
        assert!(!runtime.needs_sync(id, "unchanged"));
        assert_eq!(
            runtime.snapshot_state(Some("server-a"), id, false),
            SkillProjectionState::NotSynced
        );
    }

    #[test]
    fn skill_snapshots_never_reuse_another_servers_verified_state() {
        let id = "claude|test";
        let mut runtime = RuntimeState::default();
        runtime.select_target("server-a");
        runtime
            .states
            .insert(id.into(), SkillProjectionState::Synced);
        runtime.stamps.insert(id.into(), "unchanged".into());
        assert_eq!(
            runtime.snapshot_state(Some("server-b"), id, true),
            SkillProjectionState::NotSynced
        );
        runtime.select_target("server-b");
        assert!(runtime.states.is_empty());
        assert!(runtime.needs_sync(id, "unchanged"));
        assert_eq!(
            runtime.snapshot_state(Some("server-b"), id, true),
            SkillProjectionState::NotSynced,
            "not yet checked is not a confirmed failure"
        );
    }

    #[test]
    fn transient_skill_failures_retry_without_local_edits_but_stable_conflicts_do_not() {
        let id = "codex|test";
        let mut runtime = RuntimeState::default();
        runtime.select_target("server-a");
        runtime.stamps.insert(id.into(), "unchanged".into());
        for state in [
            SkillProjectionState::Unavailable,
            SkillProjectionState::NotSynced,
            SkillProjectionState::LocalChanged,
        ] {
            runtime.states.insert(id.into(), state);
            assert!(
                runtime.needs_sync(id, "unchanged"),
                "did not retry {state:?}"
            );
        }
        for state in [SkillProjectionState::Synced, SkillProjectionState::Conflict] {
            runtime.states.insert(id.into(), state);
            assert!(!runtime.needs_sync(id, "unchanged"));
            assert!(runtime.needs_sync(id, "changed"));
        }
        runtime.states.clear();
        assert!(runtime.needs_sync(id, "unchanged"));
    }

    #[cfg(unix)]
    fn link_directory(target: &Path, link: &Path) -> std::io::Result<()> {
        std::os::unix::fs::symlink(target, link)
    }

    #[cfg(windows)]
    fn link_directory(target: &Path, link: &Path) -> std::io::Result<()> {
        std::os::windows::fs::symlink_dir(target, link)
    }

    #[cfg(unix)]
    fn unlink_directory(link: &Path) -> std::io::Result<()> {
        fs::remove_file(link)
    }

    #[cfg(windows)]
    fn unlink_directory(link: &Path) -> std::io::Result<()> {
        fs::remove_dir(link)
    }

    #[test]
    fn skill_components_reject_traversal_shell_syntax_and_reserved_metadata() {
        for valid in ["skill-name", "SKILL.md", "reference_1"] {
            assert!(safe_component(valid));
        }
        for invalid in ["", ".", "..", "bad name", "a/b", "a;cmd", ".proxyenv-owner"] {
            assert!(!safe_component(invalid), "accepted {invalid}");
        }
        assert!(!projectable_skill_name(RemoteToolId::Codex, ".system"));
        assert!(projectable_skill_name(RemoteToolId::Claude, ".system"));
    }

    #[test]
    fn legacy_projection_store_defaults_to_no_explicit_opt_outs() {
        let store: ProjectionStore =
            serde_json::from_str(r#"{"enabled":[],"projections":[]}"#).unwrap();
        assert!(store.disabled.is_empty());
    }

    #[test]
    fn only_cc_switch_linked_skills_are_discovered_for_each_tool() {
        let mut nonce = [0_u8; 8];
        getrandom::fill(&mut nonce).unwrap();
        let temporary = std::env::temp_dir().join(format!(
            "proxyenv-skill-discovery-test-{}-{}",
            std::process::id(),
            hex::encode(nonce)
        ));
        let codex_root = temporary.join(".codex/skills");
        let claude_root = temporary.join(".claude/skills");
        let managed_root = temporary.join(".cc-switch/skills");
        let managed_skill = managed_root.join("impeccable");
        let local_skill = codex_root.join("local-only");
        let external_skill = temporary.join("external/foreign");
        fs::create_dir_all(&codex_root).unwrap();
        fs::create_dir_all(&claude_root).unwrap();
        fs::create_dir_all(&managed_skill).unwrap();
        fs::create_dir_all(&local_skill).unwrap();
        fs::create_dir_all(&external_skill).unwrap();
        fs::write(managed_skill.join("SKILL.md"), "# Managed\n").unwrap();
        fs::write(local_skill.join("SKILL.md"), "# Local\n").unwrap();
        fs::write(external_skill.join("SKILL.md"), "# Foreign\n").unwrap();
        assert!(is_direct_cc_switch_target(
            &codex_root.join("impeccable"),
            &managed_skill,
            &managed_root
        ));
        assert!(!is_direct_cc_switch_target(
            &codex_root.join("renamed"),
            &managed_skill,
            &managed_root
        ));
        assert!(!is_direct_cc_switch_target(
            &codex_root.join("foreign"),
            &external_skill,
            &managed_root
        ));
        let links_supported =
            link_directory(&managed_skill, &codex_root.join("impeccable")).is_ok();
        if links_supported {
            link_directory(&managed_skill, &claude_root.join("impeccable")).unwrap();
            link_directory(&external_skill, &codex_root.join("foreign")).unwrap();
        }

        let mut skills = Vec::new();
        collect_local_skills(RemoteToolId::Codex, &codex_root, &managed_root, &mut skills).unwrap();
        collect_local_skills(
            RemoteToolId::Claude,
            &claude_root,
            &managed_root,
            &mut skills,
        )
        .unwrap();
        let missing_claude_root = temporary.join("missing-claude/skills");
        collect_local_skills(
            RemoteToolId::Claude,
            &missing_claude_root,
            &managed_root,
            &mut skills,
        )
        .unwrap();

        let expected = if links_supported {
            vec!["codex|impeccable", "claude|impeccable"]
        } else {
            Vec::new()
        };
        assert_eq!(
            skills
                .iter()
                .map(|skill| skill.view.id.as_str())
                .collect::<Vec<_>>(),
            expected
        );
        // Discovered files use canonical paths, including Windows path prefixes.
        let canonical_managed_skill = fs::canonicalize(&managed_skill).unwrap();
        assert!(skills.iter().all(|skill| skill
            .files
            .iter()
            .all(|file| file.local_path.starts_with(&canonical_managed_skill))));
        assert!(!missing_claude_root.exists());
        if links_supported {
            unlink_directory(&codex_root.join("impeccable")).unwrap();
            unlink_directory(&claude_root.join("impeccable")).unwrap();
            unlink_directory(&codex_root.join("foreign")).unwrap();
        }
        fs::remove_dir_all(&temporary).unwrap();
    }

    #[test]
    fn manifest_hash_is_deterministic_and_requires_skill_manifest() {
        let mut nonce = [0_u8; 8];
        getrandom::fill(&mut nonce).unwrap();
        let temporary = std::env::temp_dir().join(format!(
            "proxyenv-skill-test-{}-{}",
            std::process::id(),
            hex::encode(nonce)
        ));
        fs::create_dir_all(temporary.join("references")).unwrap();
        fs::write(temporary.join("SKILL.md"), "# Test\n").unwrap();
        fs::write(temporary.join("references/example.md"), "example\n").unwrap();
        // A flat lexical sort places references.md before references/example.md,
        // unlike directory-first traversal. Both paths must use the same order.
        fs::write(temporary.join("references.md"), "index\n").unwrap();
        let first = inspect(RemoteToolId::Codex, &temporary).unwrap();
        let second = inspect(RemoteToolId::Codex, &temporary).unwrap();
        assert_eq!(first.view.hash, second.view.hash);
        assert_eq!(first.view.file_count, 3);
        assert!(first.manifest.contains("SKILL.md"));
        let mut files = Vec::new();
        let mut count = 0;
        let mut size = 0;
        metadata_stamp_directory(&temporary, &temporary, 0, &mut files, &mut count, &mut size)
            .unwrap();
        assert_eq!(
            metadata_stamp(&first).unwrap(),
            hash_metadata(files),
            "initial synchronization and polling must fingerprint nested files identically"
        );
        fs::remove_file(temporary.join("SKILL.md")).unwrap();
        assert_eq!(
            inspect(RemoteToolId::Codex, &temporary).unwrap_err(),
            "localSkillUnsafe"
        );
        fs::remove_dir_all(&temporary).unwrap();
    }
}
