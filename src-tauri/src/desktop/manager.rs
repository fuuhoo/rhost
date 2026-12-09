//! 桌面会话表：会话 id → 会话句柄。
//!
//! 与 SSH 会话表（`ssh::manager::SessionManager`）平行：前端拿到
//! `backendId` 后用它回传输入事件、设置剪贴板与断开连接。

use std::collections::HashMap;
use tokio::sync::Mutex;

use crate::desktop::DesktopHandle;

/// 桌面会话表
#[derive(Default)]
pub struct DesktopManager {
    sessions: Mutex<HashMap<String, DesktopHandle>>,
}

impl DesktopManager {
    /// 登记会话
    pub async fn insert(&self, id: String, session: DesktopHandle) {
        let mut map = self.sessions.lock().await;
        map.insert(id, session);
    }

    /// 取会话
    pub async fn get(&self, id: &str) -> Option<DesktopHandle> {
        let map = self.sessions.lock().await;
        map.get(id).cloned()
    }

    /// 移除并关闭会话
    pub async fn remove(&self, id: &str) {
        let session = {
            let mut map = self.sessions.lock().await;
            map.remove(id)
        };
        if let Some(s) = session {
            s.close();
        }
    }

    /// 关闭全部会话（应用退出时）
    pub async fn close_all(&self) {
        let map = {
            let mut map = self.sessions.lock().await;
            std::mem::take(&mut *map)
        };
        for (_, s) in map {
            s.close();
        }
    }
}
