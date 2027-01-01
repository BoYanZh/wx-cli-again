//! 联系人头像查询与导出（来自 `head_image/head_image.db`）。

use std::path::PathBuf;

use anyhow::Result;

use crate::ipc::Request;

use super::output::{print_value, resolve};
use super::transport;

pub fn cmd_avatars(
    users: Vec<String>,
    output_dir: Option<PathBuf>,
    limit: usize,
    json: bool,
) -> Result<()> {
    let users_opt = if users.is_empty() { None } else { Some(users) };
    let out_opt = output_dir.map(|p| p.to_string_lossy().into_owned());
    let resp = transport::send(Request::Avatars {
        users: users_opt,
        output_dir: out_opt,
        limit,
    })?;
    print_value(&resp.data, &resolve(json))
}
