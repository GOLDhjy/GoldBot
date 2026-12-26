use std::{ffi::OsString, path::PathBuf};

#[derive(Default, Debug)]
pub struct Launch {
    pub project: Option<PathBuf>,
    pub session: Option<String>,
}

impl Launch {
    pub fn parse(args: impl IntoIterator<Item = OsString>) -> Result<Self, &'static str> {
        let mut launch = Self::default();
        let mut args = args.into_iter();
        while let Some(arg) = args.next() {
            if arg == "--session" {
                launch.session = Some(
                    args.next()
                        .and_then(|s| s.into_string().ok())
                        .filter(|s| !s.trim().is_empty())
                        .ok_or("请指定会话 ID")?,
                );
            } else if arg == "--project" {
                launch.project = Some(
                    args.next()
                        .filter(|p| !p.is_empty())
                        .ok_or("请指定项目目录")?
                        .into(),
                );
            } else if launch.project.is_none() && !arg.to_string_lossy().starts_with('-') {
                launch.project = Some(arg.into());
            } else {
                return Err("用法：goldesk [--project 目录] [--session ID]");
            }
        }
        if launch.session.is_some() && launch.project.is_none() {
            launch.project = std::env::current_dir().ok();
        }
        Ok(launch)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn session_requires_an_id_and_keeps_project_spaces() {
        assert!(Launch::parse(["--session".into()]).is_err());
        let request =
            Launch::parse(["--session", "abc", "--project", "my project"].map(Into::into)).unwrap();
        assert_eq!(request.project, Some(PathBuf::from("my project")));
        assert_eq!(request.session.as_deref(), Some("abc"));
    }
}
