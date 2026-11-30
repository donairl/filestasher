//! Saved servers: the server dialog, connecting, and the questions a
//! login can ask (host keys, keyboard-interactive prompts).

use super::*;

/// Installed as [`sftp::CONFIRM_HOST`]: shows the question in the confirm
/// dialog. Called from the connecting task.
pub(crate) fn confirm_host(question: String) -> tokio::sync::oneshot::Receiver<bool> {
    let (answer, asked) = tokio::sync::oneshot::channel();
    on_ui(move |app| {
        // Replaces a question that was still open, which then counts as
        // answered no.
        app.state.borrow_mut().pending = Some(Pending::TrustHost(answer));
        app.open_confirm("Unknown SSH host", "Trust", question);
    });
    asked
}

/// Installed as [`sftp::ASK_PROMPTS`]: shows the login questions. Called from
/// the connecting task.
pub(crate) fn ask_prompts(
    title: String,
    text: String,
    prompts: Vec<(String, bool)>,
) -> tokio::sync::oneshot::Receiver<Vec<String>> {
    let (answer, asked) = tokio::sync::oneshot::channel();
    on_ui(move |app| app.open_prompts(title, text, prompts, answer));
    asked
}

impl App {
    pub(crate) fn sync_servers(&self) {
        let st = self.state.borrow();
        let items: Vec<ServerItem> = st
            .config
            .servers
            .iter()
            .map(|s| ServerItem {
                name: s.name.as_str().into(),
                endpoint: match s.protocol {
                    Protocol::Sftp => format!("sftp://{}", s.host).into(),
                    Protocol::Ftp => format!("ftp://{}", s.host).into(),
                    Protocol::Ftps => format!("ftps://{}", s.host).into(),
                    Protocol::S3 if s.endpoint.is_empty() => format!("AWS {}", s.region).into(),
                    Protocol::S3 => s.endpoint.as_str().into(),
                },
            })
            .collect();
        let ui = self.ui();
        if ui.get_selected_server() >= items.len() as i32 {
            ui.set_selected_server(-1);
        }
        ui.set_servers(ModelRc::new(VecModel::from(items)));
    }

    /// `duplicate` opens a copy of the profile at `index` as a new one.
    pub(crate) fn open_server_dialog(&self, index: Option<usize>, duplicate: bool) {
        let profile = {
            let mut st = self.state.borrow_mut();
            let mut profile = match index {
                Some(i) => match st.config.servers.get(i) {
                    Some(p) => p.clone(),
                    None => return,
                },
                None => ServerProfile {
                    region: "us-east-1".into(),
                    ..Default::default()
                },
            };
            if duplicate {
                profile.name.push_str(" copy");
            }
            st.editing = index.filter(|_| !duplicate);
            profile
        };
        let ui = self.ui();
        ui.set_server_dialog_title(
            if index.is_some() && !duplicate {
                "Edit server"
            } else {
                "Add server"
            }
            .into(),
        );
        ui.set_form_name(profile.name.into());
        ui.set_form_endpoint(profile.endpoint.into());
        ui.set_form_region(profile.region.into());
        ui.set_form_access_key(profile.access_key.into());
        ui.set_form_secret_key(profile.secret_key.into());
        ui.set_form_bucket(profile.bucket.into());
        ui.set_form_path_style(profile.path_style);
        ui.set_form_protocol(profile.protocol as i32);
        ui.set_form_host(profile.host.into());
        ui.set_form_password(profile.password.into());
        ui.set_form_key_file(profile.key_file.into());
        ui.set_form_jump(profile.jump.into());
        ui.set_form_jump_password(profile.jump_password.into());
        ui.set_form_message(SharedString::new());
        ui.set_server_dialog_open(true);
    }

    /// Reads and validates the server form.
    fn form_profile(&self) -> Result<ServerProfile, String> {
        let ui = self.ui();
        let p = ServerProfile {
            name: ui.get_form_name().trim().to_string(),
            endpoint: ui.get_form_endpoint().trim().to_string(),
            region: ui.get_form_region().trim().to_string(),
            access_key: ui.get_form_access_key().trim().to_string(),
            secret_key: ui.get_form_secret_key().trim().to_string(),
            path_style: ui.get_form_path_style(),
            bucket: ui.get_form_bucket().trim().to_string(),
            protocol: Protocol::from_index(ui.get_form_protocol()),
            host: ui.get_form_host().trim().to_string(),
            // Passwords may start or end with a space.
            password: ui.get_form_password().to_string(),
            key_file: ui.get_form_key_file().trim().to_string(),
            jump: ui.get_form_jump().trim().to_string(),
            jump_password: ui.get_form_jump_password().to_string(),
        };
        if p.name.is_empty() {
            return Err("Name is required.".into());
        }
        let default_port = match p.protocol {
            Protocol::S3 => 0,
            Protocol::Sftp => 22,
            Protocol::Ftp | Protocol::Ftps => 21,
        };
        if p.protocol != Protocol::S3 {
            if p.host.is_empty() {
                return Err("Host is required.".into());
            }
            // Jump hosts are an SFTP setting; FTP ignores them.
            let jumps = match p.protocol {
                Protocol::Sftp => p.jump.as_str(),
                _ => "",
            };
            let hosts = jumps.split(',').filter(|j| !j.trim().is_empty());
            for spec in hosts.chain([p.host.as_str()]) {
                // FTP without a user logs in as anonymous.
                if p.protocol.is_ftp() && !spec.contains('@') {
                    continue;
                }
                sftp::parse_host(spec, default_port).map_err(|e| format!("{e:#}."))?;
            }
            return Ok(p);
        }
        if !p.endpoint.is_empty()
            && !p.endpoint.starts_with("http://")
            && !p.endpoint.starts_with("https://")
        {
            return Err("Endpoint URL must start with http:// or https://".into());
        }
        if p.access_key.is_empty() || p.secret_key.is_empty() {
            return Err("Access key and secret key are required.".into());
        }
        Ok(p)
    }

    pub(crate) fn save_server(&self) {
        let ui = self.ui();
        let profile = match self.form_profile() {
            Ok(p) => p,
            Err(msg) => return ui.set_form_message(msg.into()),
        };
        let saved = {
            let mut st = self.state.borrow_mut();
            let mut config = st.config.clone();
            match st.editing {
                Some(i) if i < config.servers.len() => config.servers[i] = profile,
                _ => config.servers.push(profile),
            }
            // Keep the in-memory list unchanged when the write fails.
            config.save_to(&st.config_path).map(|()| st.config = config)
        };
        match saved {
            Ok(()) => {
                ui.set_server_dialog_open(false);
                self.sync_servers();
            }
            Err(e) => ui.set_form_message(format!("Save failed: {e:#}").into()),
        }
    }

    pub(crate) fn browse_key_file(&self) {
        self.rt.spawn(async move {
            let mut dialog = rfd::AsyncFileDialog::new().set_title("SSH private key");
            if let Some(ssh) = std::env::home_dir().map(|h| h.join(".ssh")) {
                dialog = dialog.set_directory(ssh);
            }
            if let Some(file) = dialog.pick_file().await {
                let path = file.path().display().to_string();
                on_ui(move |app| app.ui().set_form_key_file(path.into()));
            }
        });
    }

    pub(crate) fn test_server(&self) {
        let ui = self.ui();
        let profile = match self.form_profile() {
            Ok(p) => p,
            Err(msg) => return ui.set_form_message(msg.into()),
        };
        ui.set_form_message("Testing…".into());
        let _guard = self.rt.enter();
        let client = Remote::new(&profile);
        self.rt.spawn(async move {
            let msg = match client.test_connection(&profile.bucket).await {
                Ok(m) => m,
                Err(e) => format!("Connection failed: {e:#}"),
            };
            on_ui(move |app| app.ui().set_form_message(msg.into()));
        });
    }

    pub(crate) fn ask_delete_server(&self, index: usize) {
        let name = {
            let mut st = self.state.borrow_mut();
            let Some(p) = st.config.servers.get(index) else {
                return;
            };
            let name = p.name.clone();
            st.pending = Some(Pending::DeleteServer(index));
            name
        };
        self.open_confirm(
            "Confirm delete",
            "Delete",
            format!("Remove server \"{name}\" from the saved settings?"),
        );
    }

    pub(crate) fn connect(&self, index: usize) {
        let Some(profile) = self.state.borrow().config.servers.get(index).cloned() else {
            return;
        };
        let client = {
            let _guard = self.rt.enter();
            Remote::new(&profile)
        };
        let tab_client = client.clone();
        let id = {
            let mut st = self.state.borrow_mut();
            st.next_tab_id += 1;
            let id = st.next_tab_id;
            st.tabs.push(Tab {
                id,
                title: profile.name.clone(),
                client: tab_client,
                // SFTP and FTP have no buckets: one unnamed, pinned bucket
                // holds the whole remote file system.
                bucket: match profile.protocol {
                    Protocol::S3 => (!profile.bucket.is_empty()).then(|| profile.bucket.clone()),
                    _ => Some(String::new()),
                },
                prefix: String::new(),
                entries: Vec::new(),
                selected: Vec::new(),
                status: String::new(),
                busy: false,
                next_token: None,
                filter: String::new(),
                connecting: true,
                pinned_bucket: profile.protocol != Protocol::S3 || !profile.bucket.is_empty(),
                generation: 0,
            });
            st.active = Some(st.tabs.len() - 1);
            id
        };
        self.reset_search_box();
        if profile.protocol == Protocol::S3 {
            return self.load(id);
        }
        // The start folder is known only once connected.
        if let Some(t) = self.state.borrow_mut().tab_mut(id) {
            t.busy = true;
            t.status = "Connecting…".into();
        }
        self.sync_view();
        self.rt.spawn(async move {
            let start = client.start_prefix().await;
            on_ui(move |app| match start {
                Ok(prefix) => {
                    if let Some(t) = app.state.borrow_mut().tab_mut(id) {
                        t.prefix = prefix;
                    }
                    app.load(id);
                }
                Err(e) => app.loaded(id, 0, Err(e)),
            });
        });
    }

    /// Shows the questions of an SSH login and keeps where the answers go.
    fn open_prompts(
        &self,
        title: String,
        text: String,
        prompts: Vec<(String, bool)>,
        answer: tokio::sync::oneshot::Sender<Vec<String>>,
    ) {
        // A dialog still open is replaced; its login counts as cancelled.
        self.state.borrow_mut().prompt_answer = Some(answer);
        let fields: Vec<PromptField> = prompts
            .into_iter()
            .map(|(label, echo)| PromptField {
                label: label.trim().into(),
                secret: !echo,
                value: SharedString::new(),
            })
            .collect();
        let ui = self.ui();
        ui.set_prompt_title(title.into());
        ui.set_prompt_text(text.trim().into());
        ui.set_prompt_fields(ModelRc::new(VecModel::from(fields)));
        ui.set_prompt_open(true);
    }

    pub(crate) fn prompt_answered(&self, ok: bool) {
        let Some(answer) = self.state.borrow_mut().prompt_answer.take() else {
            return;
        };
        if ok {
            let fields = self.ui().get_prompt_fields();
            let _ = answer.send(fields.iter().map(|f| f.value.to_string()).collect());
        }
        // Dropping `answer` without sending cancels the login.
        self.ui()
            .set_prompt_fields(ModelRc::new(VecModel::<PromptField>::default()));
    }
}
