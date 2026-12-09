//! 跳板路由：目标主机 → 跳板主机的路由表。
//!
//! 一条路由回答的是「这台目标机怎么连」：经哪台跳板机过去，走几级。
//! 路由表是独立于主机的配置（`jump_routes.json`），因此：
//! - 同一台跳板机可以挂多台目标（跳板机作为中枢）；
//! - 路由可以停用（`stopped`）：配置保留，但新连接改走直连；
//! - 跳板机被删除时，引用它的路由要一并清理，否则连接时才会暴露断链。
//!
//! 链解析（[`resolve_chain`]）是纯逻辑，不碰 IO：给定路由表与主机表，
//! 算出目标机的跳板链（按连接顺序：最外层在前）。环检测与断链检测都在这里做，
//! 前端不必重复这套判断。

use std::collections::HashMap;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use tauri::{AppHandle, Manager};

use crate::store::StoredHost;

/// 一条跳板路由（目标主机 → 跳板主机）
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct StoredJumpRoute {
    /// 路由 ID（UUID v4）
    pub id: String,
    /// 目标主机 id（`StoredHost.id`）
    pub target_id: String,
    /// 跳板主机 id（`StoredHost.id`）
    pub jump_id: String,
    /// 停用：路由仍在表里，但新连接直连目标，不经跳板
    #[serde(default)]
    pub stopped: bool,
    /// shell 中继模式：跳板机只给 shell（要先切账号）时，用终端字节流中继，
    /// 而不是 direct-tcpip 通道
    #[serde(default)]
    pub via_shell: bool,
    /// 中继前在跳板机上敲入的命令（如切换账号），一行
    #[serde(default)]
    pub relay_prelude: String,
    /// 中继程序：把标准输入输出接到目标，默认 `nc %h %p`
    #[serde(default)]
    pub relay_command: String,
}

/// 落盘文件结构
#[derive(Debug, Serialize, Deserialize)]
struct JumpRoutesFile {
    version: u32,
    routes: Vec<StoredJumpRoute>,
}

const FILE_VERSION: u32 = 1;
const FILE_NAME: &str = "jump_routes.json";

/// 落盘路径（与应用数据目录同级）
pub(crate) fn jump_routes_path(app: &AppHandle) -> Result<PathBuf, String> {
    let dir = app
        .path()
        .app_data_dir()
        .map_err(|e| format!("获取应用数据目录失败: {e}"))?;
    Ok(dir.join(FILE_NAME))
}

/// 读取全部路由（文件不存在或损坏时返回空表，不阻断启动）
pub fn load_jump_routes(app: &AppHandle) -> Result<Vec<StoredJumpRoute>, String> {
    let path = jump_routes_path(app)?;
    let text = match std::fs::read_to_string(&path) {
        Ok(t) => t,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(e) => return Err(format!("读取跳板路由失败: {e}")),
    };
    match serde_json::from_str::<JumpRoutesFile>(&text) {
        Ok(file) => Ok(file.routes),
        Err(e) => Err(format!("解析跳板路由失败: {e}")),
    }
}

/// 写回全部路由（原子写：先写临时文件再改名，避免半截文件）
pub(crate) fn write_jump_routes(path: &Path, routes: &[StoredJumpRoute]) -> Result<(), String> {
    let file = JumpRoutesFile {
        version: FILE_VERSION,
        routes: routes.to_vec(),
    };
    let text = serde_json::to_string_pretty(&file).map_err(|e| format!("序列化跳板路由失败: {e}"))?;
    let tmp = path.with_extension("json.tmp");
    std::fs::write(&tmp, text).map_err(|e| format!("写入跳板路由失败: {e}"))?;
    std::fs::rename(&tmp, path).map_err(|e| format!("替换跳板路由文件失败: {e}"))?;
    Ok(())
}

/// 新增或更新一条路由（按 id 覆盖）
pub fn upsert_jump_route(app: &AppHandle, route: StoredJumpRoute) -> Result<(), String> {
    let mut routes = load_jump_routes(app)?;
    match routes.iter_mut().find(|r| r.id == route.id) {
        Some(existing) => *existing = route,
        None => routes.push(route),
    }
    let path = jump_routes_path(app)?;
    write_jump_routes(&path, &routes)
}

/// 删除一条路由
pub fn delete_jump_route(app: &AppHandle, id: &str) -> Result<(), String> {
    let mut routes = load_jump_routes(app)?;
    routes.retain(|r| r.id != id);
    let path = jump_routes_path(app)?;
    write_jump_routes(&path, &routes)
}

/// 删除引用了这些主机的全部路由（主机被删时级联清理）。
/// 返回被清理的路由条数。
pub fn remove_routes_for_hosts(app: &AppHandle, host_ids: &[String]) -> Result<usize, String> {
    let mut routes = load_jump_routes(app)?;
    let before = routes.len();
    routes.retain(|r| !host_ids.contains(&r.target_id) && !host_ids.contains(&r.jump_id));
    let removed = before - routes.len();
    if removed == 0 {
        return Ok(0);
    }
    let path = jump_routes_path(app)?;
    write_jump_routes(&path, &routes)?;
    Ok(removed)
}

/// 链解析的结果：目标机的跳板链（按连接顺序，最外层在前）
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RouteHop {
    /// 跳板主机 id
    pub host_id: String,
    /// 跳板主机地址
    pub address: String,
    /// 跳板主机端口
    pub port: u16,
    /// 跳板主机账号
    pub user: String,
    /// 该跳板是否为 shell 中继模式
    pub via_shell: bool,
    /// 中继前敲入的命令
    pub relay_prelude: String,
    /// 中继程序
    pub relay_command: String,
}

/// 跳板链解析失败的原因
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ChainError {
    /// 路由环：跳板链绕回已出现的主机
    Cycle,
    /// 路由指向的跳板主机已不存在
    MissingJump(String),
    /// 路由数量超出上限（防御：正常链路不会超过几跳）
    TooDeep,
}

impl std::fmt::Display for ChainError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            ChainError::Cycle => write!(f, "跳板路由成环"),
            ChainError::MissingJump(id) => write!(f, "跳板路由失效：跳板主机 {id} 不存在"),
            ChainError::TooDeep => write!(f, "跳板链过深"),
        }
    }
}

/// 解析目标主机的跳板链（按连接顺序：最外层跳板在前，挨着目标的在后）。
///
/// - `stopped` 的路由视为不存在：新连接直连目标。
/// - 链走成环、跳板主机缺失都算断链，调用方据此提示「跳板路由已失效」。
/// - 目标主机自身也可以是别的目标的跳板，因此链可以有多级。
pub fn resolve_chain(
    routes: &[StoredJumpRoute],
    hosts: &HashMap<String, StoredHost>,
    target_id: &str,
) -> Result<Vec<RouteHop>, ChainError> {
    // target → route（同一目标只允许一条路由，后写入的覆盖先写入的）
    let mut by_target: HashMap<&str, &StoredJumpRoute> = HashMap::new();
    for route in routes {
        if route.stopped {
            continue;
        }
        by_target.insert(route.target_id.as_str(), route);
    }

    let mut chain: Vec<RouteHop> = Vec::new();
    let mut seen: Vec<String> = vec![target_id.to_string()];
    let mut current = target_id.to_string();
    // 路由表条数是链长的上界：每跳消耗一条路由，额外一跳即视为异常
    for _ in 0..=routes.len() {
        let Some(route) = by_target.get(current.as_str()) else {
            // 上面是从目标往外走（挨着目标的先入链），连接顺序相反：最外层先连
            chain.reverse();
            return Ok(chain);
        };
        let Some(jump) = hosts.get(&route.jump_id) else {
            return Err(ChainError::MissingJump(route.jump_id.clone()));
        };
        // 环：跳回已出现的主机
        if seen.iter().any(|id| id == &jump.id) {
            return Err(ChainError::Cycle);
        }
        seen.push(jump.id.clone());
        chain.push(RouteHop {
            host_id: jump.id.clone(),
            address: jump.ip.clone(),
            port: jump.port,
            user: jump.user.clone(),
            via_shell: route.via_shell,
            relay_prelude: route.relay_prelude.clone(),
            relay_command: route.relay_command.clone(),
        });
        current = jump.id.clone();
    }
    Err(ChainError::TooDeep)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn host(id: &str) -> StoredHost {
        StoredHost {
            id: id.to_string(),
            conn_type: "ssh".to_string(),
            user: format!("user@{id}"),
            ip: format!("10.0.0.{id}"),
            port: 22,
            os: String::new(),
            color: "green".to_string(),
            label: "L".to_string(),
            tag: String::new(),
            group: String::new(),
            key_path: None,
            extra: serde_json::Value::Null,
            updated_at: 0,
        }
    }

    fn route(id: &str, target: &str, jump: &str) -> StoredJumpRoute {
        StoredJumpRoute {
            id: id.to_string(),
            target_id: target.to_string(),
            jump_id: jump.to_string(),
            stopped: false,
            via_shell: false,
            relay_prelude: String::new(),
            relay_command: String::new(),
        }
    }

    fn hosts(ids: &[&str]) -> HashMap<String, StoredHost> {
        ids
            .iter()
            .map(|id| (id.to_string(), host(id)))
            .collect()
    }

    #[test]
    fn 无路由时链为空() {
        let hs = hosts(&["t"]);
        assert_eq!(resolve_chain(&[], &hs, "t").unwrap(), vec![]);
    }

    #[test]
    fn 单跳链由近及远() {
        let hs = hosts(&["t", "j"]);
        let routes = vec![route("r1", "t", "j")];
        let chain = resolve_chain(&routes, &hs, "t").unwrap();
        assert_eq!(chain.len(), 1);
        assert_eq!(chain[0].host_id, "j");
        assert_eq!(chain[0].address, "10.0.0.j");
    }

    #[test]
    fn 多级链按连接顺序排列() {
        // t 经 j2，j2 经 j1：连接顺序应是 [j1, j2]（先连最外层）
        let hs = hosts(&["t", "j1", "j2"]);
        let routes = vec![route("r1", "t", "j2"), route("r2", "j2", "j1")];
        let chain = resolve_chain(&routes, &hs, "t").unwrap();
        let ids: Vec<&str> = chain.iter().map(|h| h.host_id.as_str()).collect();
        assert_eq!(ids, vec!["j1", "j2"]);
    }

    #[test]
    fn 停用的路由视为直连() {
        let hs = hosts(&["t", "j"]);
        let mut r = route("r1", "t", "j");
        r.stopped = true;
        assert!(resolve_chain(&[r], &hs, "t").unwrap().is_empty());
    }

    #[test]
    fn 成环判为断链() {
        let hs = hosts(&["a", "b"]);
        let routes = vec![route("r1", "a", "b"), route("r2", "b", "a")];
        assert_eq!(resolve_chain(&routes, &hs, "a"), Err(ChainError::Cycle));
    }

    #[test]
    fn 自环判为断链() {
        let hs = hosts(&["a"]);
        let routes = vec![route("r1", "a", "a")];
        assert_eq!(resolve_chain(&routes, &hs, "a"), Err(ChainError::Cycle));
    }

    #[test]
    fn 跳板主机缺失判为失效() {
        let hs = hosts(&["t"]);
        let routes = vec![route("r1", "t", "gone")];
        assert_eq!(
            resolve_chain(&routes, &hs, "t"),
            Err(ChainError::MissingJump("gone".to_string()))
        );
    }

    #[test]
    fn 同一目标后写入的路由覆盖先写入的() {
        let hs = hosts(&["t", "j1", "j2"]);
        let routes = vec![route("r1", "t", "j1"), route("r2", "t", "j2")];
        let chain = resolve_chain(&routes, &hs, "t").unwrap();
        assert_eq!(chain[0].host_id, "j2");
    }
}
