//! Init script support for shells.

use std::path::PathBuf;

use crate::{ExecutionResult, Shell, error, extensions, interp};

/// Behavior for loading profile files.
#[derive(Default)]
pub enum ProfileLoadBehavior {
    /// Load the default profile files.
    #[default]
    LoadDefault,
    /// Skip loading profile files.
    Skip,
}

impl ProfileLoadBehavior {
    /// Returns whether profile loading should be skipped.
    pub const fn skip(&self) -> bool {
        matches!(self, Self::Skip)
    }
}

/// Behavior for loading rc files.
#[derive(Default)]
pub enum RcLoadBehavior {
    /// Load the default rc files.
    #[default]
    LoadDefault,
    /// Load a custom rc file; do not load defaults.
    LoadCustom(PathBuf),
    /// Skip loading rc files.
    Skip,
}

impl RcLoadBehavior {
    /// Returns whether rc loading should be skipped.
    pub const fn skip(&self) -> bool {
        matches!(self, Self::Skip)
    }
}

impl<SE: extensions::ShellExtensions> Shell<SE> {
    /// Loads and executes standard shell configuration files (i.e., rc and profile), and then
    /// loads the history file (if command history is enabled). History is loaded last since
    /// the configuration files may change `HISTFILE`.
    ///
    /// # Arguments
    ///
    /// * `profile_behavior` - Behavior for loading profile files.
    /// * `rc_behavior` - Behavior for loading rc files.
    pub async fn load_config(
        &mut self,
        profile_behavior: &ProfileLoadBehavior,
        rc_behavior: &RcLoadBehavior,
    ) -> Result<(), error::Error> {
        self.load_config_files(profile_behavior, rc_behavior)
            .await?;

        // As bash does, skip the file if startup files already added entries (e.g. via
        // `history -s`). Do NOT fail if we can't load history.
        if self.options.enable_command_history
            && self
                .history
                .as_ref()
                .is_none_or(crate::history::History::is_empty)
            && let Ok(Some(history)) = self.load_history()
        {
            self.history = Some(history);
        }

        Ok(())
    }

    async fn load_config_files(
        &mut self,
        profile_behavior: &ProfileLoadBehavior,
        rc_behavior: &RcLoadBehavior,
    ) -> Result<(), error::Error> {
        let mut params = self.default_exec_params();
        params.stay_in_process_group();

        if self.options.login_shell {
            // --noprofile means skip this.
            if matches!(profile_behavior, ProfileLoadBehavior::Skip) {
                return Ok(());
            }

            //
            // Source the system profile if it exists.
            //
            // Next source the first of these that exists and is readable (if any):
            //     * ~/.bash_profile
            //     * ~/.bash_login
            //     * ~/.profile
            //
            if let Some(system_profile) = crate::sys::fs::get_system_profile_path() {
                self.source_if_exists(system_profile, &params).await?;
            }
            if let Some(home_path) = self.home_dir() {
                if self.options.sh_mode {
                    self.source_if_exists(home_path.join(".profile").as_path(), &params)
                        .await?;
                } else {
                    if !self
                        .source_if_exists(home_path.join(".bash_profile").as_path(), &params)
                        .await?
                    {
                        if !self
                            .source_if_exists(home_path.join(".bash_login").as_path(), &params)
                            .await?
                        {
                            self.source_if_exists(home_path.join(".profile").as_path(), &params)
                                .await?;
                        }
                    }
                }
            }
        } else if self.options.interactive {
            match rc_behavior {
                _ if self.options.sh_mode => (),
                RcLoadBehavior::Skip => (),
                RcLoadBehavior::LoadCustom(rc_file) => {
                    // If an explicit rc file is provided, source it.
                    self.source_if_exists(rc_file, &params).await?;
                }
                RcLoadBehavior::LoadDefault => {
                    //
                    // Otherwise, for non-login interactive shells, load in this order:
                    //
                    //     system rc file (e.g. /etc/bash.bashrc on Unix)
                    //     ~/.bashrc
                    //
                    if let Some(system_rc) = crate::sys::fs::get_system_rc_path() {
                        self.source_if_exists(system_rc, &params).await?;
                    }
                    if let Some(home_path) = self.home_dir() {
                        self.source_if_exists(home_path.join(".bashrc").as_path(), &params)
                            .await?;
                        self.source_if_exists(home_path.join(".brushrc").as_path(), &params)
                            .await?;
                    }
                }
            }
        }

        Ok(())
    }

    /// Runs the file that `BASH_ENV` names, which a program follows in a shell that isn't
    /// interactive. Returns a result only if the file ended the shell.
    ///
    /// # Arguments
    ///
    /// * `params` - Execution parameters.
    pub(super) async fn run_env_file(
        &mut self,
        params: &interp::ExecutionParameters,
    ) -> Result<Option<ExecutionResult>, error::Error> {
        let options = &self.options;
        if !options.reads_env_file || options.interactive || options.posix_mode {
            return Ok(None);
        }
        let named = self.env_str("BASH_ENV").unwrap_or_default().into_owned();
        if named.is_empty() {
            return Ok(None);
        }

        // The value is read as if in double quotes, which leaves a Windows path as it is; a
        // tilde counts in what that gives.
        let quoted = std::format!("\"{}\"", named.replace('"', "\\\""));
        let mut name = self.basic_expand_string(params, quoted).await?;
        if name.starts_with('~') {
            let end = name.find('/').unwrap_or(name.len());
            let (home, _) = name.split_at(end);
            let folder = self.basic_expand_string(params, home).await?;
            name.replace_range(..end, &folder);
        }
        if name.is_empty() || !self.absolute_path(&name).exists() {
            return Ok(None);
        }

        let result = self
            .source_script(name, std::iter::empty::<String>(), params)
            .await;
        let result = match result {
            Ok(result) => result,
            Err(err) => {
                self.display_error(&mut params.stderr(self), &err)?;
                return Ok(None);
            }
        };
        if result.is_exit() {
            return Ok(Some(result));
        }
        Ok(None)
    }
}
