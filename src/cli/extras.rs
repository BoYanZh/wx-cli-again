//! 群聊公告、关注公众号、群接龙、转账/红包账单 CLI 命令。

use anyhow::Result;

use crate::ipc::Request;

use super::history::{parse_time, parse_time_end};
use super::output::{print_value, resolve};
use super::transport;

pub fn cmd_groups(
    query: Option<String>,
    with_announcement: bool,
    limit: usize,
    json: bool,
) -> Result<()> {
    let resp = transport::send(Request::Groups {
        query,
        with_announcement,
        limit,
    })?;
    print_value(&resp.data, &resolve(json))
}

pub fn cmd_biz_accounts(query: Option<String>, limit: usize, json: bool) -> Result<()> {
    let resp = transport::send(Request::BizAccounts { query, limit })?;
    print_value(&resp.data, &resolve(json))
}

pub fn cmd_solitaires(
    chat: Option<String>,
    query: Option<String>,
    limit: usize,
    json: bool,
) -> Result<()> {
    let resp = transport::send(Request::Solitaires { chat, query, limit })?;
    print_value(&resp.data, &resolve(json))
}

pub fn cmd_payments(
    chat: Option<String>,
    since: Option<String>,
    until: Option<String>,
    limit: usize,
    json: bool,
) -> Result<()> {
    let since_ts = since.as_deref().map(parse_time).transpose()?;
    let until_ts = until.as_deref().map(parse_time_end).transpose()?;
    let resp = transport::send(Request::Payments {
        chat,
        since: since_ts,
        until: until_ts,
        limit,
    })?;
    print_value(&resp.data, &resolve(json))
}
