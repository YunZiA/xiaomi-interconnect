//! 可信身份和查找设备的显式关联。名称、机型、IP 和短 ID 都不能单独决定响铃目标。

use crate::services::micloud::{CloudFindDeviceView, FIND_CMD_RING, FIND_CMD_STOP_RING};
use anyhow::{ensure, Context, Result};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::{collections::BTreeMap, path::Path};

/// 界面只拿到本次选择所需的标识摘要，不传递定位、凭证或完整 DID。
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub(crate) struct CloudPeerOptions {
    pub scope: String,
    pub devices: Vec<CloudPeerOption>,
    pub selected: Option<String>,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub(crate) struct CloudPeerOption {
    pub key: String,
    pub label: String,
    pub can_ring: bool,
}

fn key(id: &str) -> String {
    hex::encode(Sha256::digest(id.as_bytes()))
}

/// 文件位于账号与本机身份的独立目录中，以完整证书 DID 的摘要作索引。
#[derive(Default, Serialize, Deserialize)]
pub(crate) struct Bindings(BTreeMap<String, String>);

impl Bindings {
    pub(crate) fn load(root: &Path) -> Result<Self> {
        match std::fs::read(root.join("cloud-peers.json")) {
            Ok(bytes) => Ok(serde_json::from_slice(&bytes)?),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(Self::default()),
            Err(error) => Err(error.into()),
        }
    }

    pub(crate) fn save(&self, root: &Path) -> Result<()> {
        crate::host::atomic_file::write(&root.join("cloud-peers.json"), &serde_json::to_vec(self)?)?;
        Ok(())
    }

    pub(crate) fn target(&self, did: &str) -> Option<&str> {
        let fid = self.0.get(&key(did))?;
        (!fid.trim().is_empty() && self.0.values().filter(|v| *v == fid).count() == 1)
            .then_some(fid.as_str())
    }

    pub(crate) fn options(&self, did: &str, scope: String, list: &[CloudFindDeviceView]) -> CloudPeerOptions {
        let devices = list.iter().map(|item| {
            let suffix = item.fid.chars().rev().take(4).collect::<Vec<_>>().into_iter().rev().collect::<String>();
            CloudPeerOption {
                key: key(&item.fid),
                label: format!("{} · …{suffix}", item.display_name),
                can_ring: item.can_ring,
            }
        }).collect();
        CloudPeerOptions { scope, devices, selected: self.target(did).map(key) }
    }

    pub(crate) fn select(
        &mut self, did: &str, choice: Option<&str>, list: &[CloudFindDeviceView],
    ) -> Result<()> {
        let peer = key(did);
        if let Some(choice) = choice {
            let mut matches = list.iter().filter(|item| key(&item.fid) == choice);
            let item = matches.next().context("所选云设备已不可用")?;
            ensure!(matches.next().is_none() && !item.fid.trim().is_empty(), "无法唯一识别云设备");
            ensure!(!self.0.iter().any(|(id, fid)| id != &peer && fid == &item.fid),
                "云设备已关联另一台可信设备");
            self.0.insert(peer, item.fid.clone());
        } else {
            self.0.remove(&peer);
        }
        Ok(())
    }
}

/// 对列表和状态接口都按当前账号及完整目标标识验证，排除共享设备与其他账号。
pub(crate) fn same_account_list(uid: &str, mut list: Vec<CloudFindDeviceView>) -> Vec<CloudFindDeviceView> {
    list.retain(|item| !uid.is_empty() && item.user_id == uid && !item.fid.trim().is_empty());
    list
}

pub(crate) fn ring_command(item: &CloudFindDeviceView, start: bool) -> Result<(i32, i32)> {
    if start {
        ensure!(item.ring_component_online && item.can_ring, "云端设备离线或不支持响铃");
        Ok((item.default_component_id, FIND_CMD_RING))
    } else {
        ensure!(item.can_stop_ring, "云端设备不支持停止响铃");
        Ok((item.stop_ring_component_id.context("缺少停止响铃组件")?, FIND_CMD_STOP_RING))
    }
}

pub(crate) fn confirmed(
    before: &CloudFindDeviceView,
    item: &CloudFindDeviceView,
    message_id: &str,
    component_id: i32,
    start: bool,
) -> bool {
    let same_command = |receipt: &crate::services::micloud::FindRingReceipt| {
        receipt.message_id == message_id && receipt.component_id == component_id
    };
    if message_id.trim().is_empty() || before.ring_receipts.iter().any(same_command) {
        return false;
    }
    let mut matches = item.ring_receipts.iter().filter(|receipt| same_command(receipt)).peekable();
    matches.peek().is_some() && matches.all(|receipt| receipt.ringing == start)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::services::micloud::FindRingReceipt;

    #[test]
    fn matching_names_never_bind_and_duplicate_or_foreign_targets_fail_closed() {
        let device = |uid: &str, fid: &str| CloudFindDeviceView {
            user_id: uid.into(), fid: fid.into(), display_name: "示例设备".into(), ..Default::default()
        };
        let list = same_account_list("sample", vec![
            device("other", "foreign"), device("sample", "fixture-one"), device("sample", "fixture-two")
        ]);
        assert_eq!(list.len(), 2);
        let mut bindings = Bindings::default();
        assert!(bindings.target("peer").is_none());
        assert!(bindings.select("peer", Some(&key("foreign")), &list).is_err());
        let choice = key("fixture-two");
        bindings.select("peer", Some(&choice), &list).unwrap();
        assert_eq!(bindings.target("peer"), Some("fixture-two"));
        assert!(bindings.select("other", Some(&choice), &list).is_err());
        let repeated = vec![list[1].clone(), list[1].clone()];
        assert!(bindings.select("peer", Some(&choice), &repeated).is_err());
        bindings.select("peer", None, &[]).unwrap();
        assert!(bindings.target("peer").is_none());
    }

    #[test]
    fn stop_requires_its_own_capability_and_receipt_matches_each_request() {
        let mut item = CloudFindDeviceView {
            online: true, can_ring: true, ring_component_online: true, ..Default::default()
        };
        assert_eq!(ring_command(&item, true).unwrap(), (0, FIND_CMD_RING));
        assert!(ring_command(&item, false).is_err());
        item.can_stop_ring = true;
        item.stop_ring_component_id = Some(9);
        assert_eq!(ring_command(&item, false).unwrap(), (9, FIND_CMD_STOP_RING));
        let before = item.clone();
        assert!(!confirmed(&before, &item, "current", 9, false));
        item.ring_receipts.push(FindRingReceipt { message_id: "current".into(), component_id: 9, ringing: false });
        assert!(!confirmed(&before, &item, "old", 9, false));
        assert!(!confirmed(&before, &item, "current", 0, false));
        assert!(!confirmed(&before, &item, "current", 9, true));
        assert!(confirmed(&before, &item, "current", 9, false));
        assert!(!confirmed(&item, &item, "current", 9, false));
        item.ring_receipts.push(FindRingReceipt { message_id: "current".into(), component_id: 9, ringing: true });
        assert!(!confirmed(&before, &item, "current", 9, false));
    }
}
