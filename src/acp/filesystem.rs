//! 编辑器按能力提供整份文本的读写。行号、范围裁剪、版本与写入保护由文件工具统一处理。

use std::time::Duration;

use agent_client_protocol::{
    ErrorCode,
    v1::schema::{ReadTextFileRequest, SessionId, WriteTextFileRequest},
};
use anyhow::{Context, bail};

use super::{capabilities::Client, protocol_path};
use crate::tools::file_edits::{BufferRead, FileHost, TextFileReader};

const FILE_REQUEST_TIMEOUT: Duration = Duration::from_secs(30);

pub(super) fn host(client: &Client, id: &SessionId) -> FileHost {
    let host = FileHost::new(reader(client, id));
    if !client.capabilities.fs.write_text_file {
        return host;
    }
    let cx = client.cx.clone();
    let id = id.clone();
    host.with_writer(move |path, text| {
        let request = WriteTextFileRequest::new(id.clone(), protocol_path(&path), text);
        let cx = cx.clone();
        async move {
            // 取消时直接丢弃请求，由 SDK 发送取消通知。不能重试或在本机补写。
            let response =
                tokio::time::timeout(FILE_REQUEST_TIMEOUT, cx.send_request(request).block_task())
                    .await
                    .context("等待编辑器写入超时，结果未知，请重新 read")?;
            match response {
                Ok(_) => Ok(()),
                Err(e) if e.code == ErrorCode::REQUEST_CANCELLED => {
                    bail!("编辑器已取消写入，请重新 read")
                }
                Err(_) => bail!("无法确认编辑器写入结果，未回退到磁盘，请重新 read"),
            }
        }
    })
}

fn reader(client: &Client, id: &SessionId) -> Option<TextFileReader> {
    if !client.capabilities.fs.read_text_file {
        return None;
    }
    let cx = client.cx.clone();
    let id = id.clone();
    let expose_workers = client.capabilities.subagents.is_some();
    let writer = client.capabilities.fs.write_text_file;
    Some(TextFileReader::new(move |path, worker| {
        let editable = writer && worker.is_none();
        let session = worker
            .filter(|_| expose_workers)
            .map_or_else(|| id.clone(), |child| SessionId::new(child.to_string()));
        let request = ReadTextFileRequest::new(session, protocol_path(&path));
        let cx = cx.clone();
        async move {
            let response =
                tokio::time::timeout(FILE_REQUEST_TIMEOUT, cx.send_request(request).block_task())
                    .await
                    .context("等待编辑器读取文件超时，未回退到磁盘")?;
            match response {
                Ok(reply) if editable => Ok(BufferRead::Editable(reply.content)),
                Ok(reply) => Ok(BufferRead::Text(reply.content)),
                Err(e) if e.code == ErrorCode::METHOD_NOT_FOUND => Ok(BufferRead::Unsupported),
                // 文件和会话共用 -32002。会话失效时不能把它当作编辑器确认的新文件。
                Err(e)
                    if e.code == ErrorCode::RESOURCE_NOT_FOUND
                        && e.data.as_ref().is_none_or(|d| d.get("sessionId").is_none()) =>
                {
                    Ok(BufferRead::Missing)
                }
                Err(e) if e.code == ErrorCode::REQUEST_CANCELLED => bail!("编辑器已取消读取"),
                Err(_) => bail!("编辑器拒绝或无法读取文件，未回退到磁盘"),
            }
        }
    }))
}
