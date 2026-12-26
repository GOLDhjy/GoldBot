//! 只向编辑器发布后端可执行的模板和技能，正文不进入命令菜单或历史回放。

use agent_client_protocol::v1::schema::{
    AvailableCommand, AvailableCommandInput, AvailableCommandsUpdate, SessionUpdate,
    UnstructuredCommandInput,
};

use goldbot_core::tools::command::{Command, CommandAction};

pub(super) fn available(user_commands: &[Command]) -> SessionUpdate {
    let commands = user_commands
        .iter()
        .filter(|cmd| {
            matches!(
                cmd.action,
                CommandAction::Template(_) | CommandAction::Skill(_)
            )
        })
        .map(|cmd| {
            let hint = cmd.argument_hint.as_deref().unwrap_or("补充要求（可选）");
            AvailableCommand::new(&cmd.name, &cmd.description).input(
                AvailableCommandInput::Unstructured(UnstructuredCommandInput::new(hint)),
            )
        })
        .collect();
    SessionUpdate::AvailableCommandsUpdate(AvailableCommandsUpdate::new(commands))
}
