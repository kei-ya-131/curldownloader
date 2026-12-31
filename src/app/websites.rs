use super::*;
use crate::model::{SiteRule, SiteRules};
use std::sync::mpsc;

pub(super) struct Manager {
    open: bool,
    host: String,
    edit: SiteRule,
    rules: SiteRules,
    history: Vec<String>,
    read: Option<Receiver<(SiteRules, Vec<String>)>>,
    write: Option<Receiver<Result<(), String>>>,
    message: String,
}

impl Default for Manager {
    fn default() -> Self {
        Self {
            open: false,
            host: String::new(),
            edit: SiteRule {
                mode: DownloadMode::Smart,
                limit: 4,
                per_second: None,
            },
            rules: SiteRules::new(),
            history: vec![],
            read: None,
            write: None,
            message: String::new(),
        }
    }
}

impl Manager {
    pub(super) fn open(&mut self, tx: &Sender<EngineCommand>) {
        self.open = true;
        let (response, rx) = mpsc::channel();
        if tx.send(EngineCommand::GetSites { response }).is_ok() {
            self.read = Some(rx);
        }
    }
    fn save(&mut self, tx: &Sender<EngineCommand>, rule: Option<SiteRule>) {
        let (response, rx) = mpsc::channel();
        if tx
            .send(EngineCommand::SetSiteRule {
                host: self.host.clone(),
                rule,
                response,
            })
            .is_ok()
        {
            self.write = Some(rx);
        }
    }
    pub(super) fn show(&mut self, ctx: &egui::Context, tx: &Sender<EngineCommand>) {
        if !self.open {
            return;
        }
        if let Some(Ok((rules, history))) = self.read.as_ref().map(Receiver::try_recv) {
            self.rules = rules;
            self.history = history;
            self.read = None;
        }
        if let Some(Ok(result)) = self.write.as_ref().map(Receiver::try_recv) {
            self.message = result.map_or_else(|e| e, |()| "網站規則已更新".to_owned());
            self.write = None;
            self.open(tx);
        }
        let mut open = true;
        egui::Window::new("網站管理")
            .open(&mut open)
            .default_width(540.0)
            .vscroll(true)
            .show(ctx, |ui| {
                ui.weak("設定只適用於指定網域。留空的請求頻率由程式自動調節。");
                ui.horizontal(|ui| {
                    ui.label("網域");
                    ui.add(egui::TextEdit::singleline(&mut self.host).hint_text("example.org"));
                });
                ui.horizontal_wrapped(|ui| {
                    for mode in [
                        DownloadMode::Smart,
                        DownloadMode::Capped,
                        DownloadMode::Fixed,
                        DownloadMode::Single,
                    ] {
                        ui.selectable_value(&mut self.edit.mode, mode, mode.label());
                    }
                });
                if matches!(self.edit.mode, DownloadMode::Capped | DownloadMode::Fixed) {
                    ui.horizontal(|ui| {
                        ui.label(if self.edit.mode == DownloadMode::Capped {
                            "並行上限"
                        } else {
                            "並行目標"
                        });
                        ui.add(egui::DragValue::new(&mut self.edit.limit).range(1..=u16::MAX));
                    });
                }
                ui.horizontal(|ui| {
                    let mut enabled = self.edit.per_second.is_some();
                    if ui.checkbox(&mut enabled, "限制每秒新增請求").changed() {
                        self.edit.per_second = enabled.then_some(1);
                    }
                    if let Some(n) = &mut self.edit.per_second {
                        ui.add(egui::DragValue::new(n).range(1..=u16::MAX).suffix(" 次"));
                    }
                });
                ui.horizontal_wrapped(|ui| {
                    if ui
                        .add_enabled(self.write.is_none(), egui::Button::new("儲存規則"))
                        .clicked()
                    {
                        self.save(tx, Some(self.edit));
                    }
                    if ui
                        .add_enabled(
                            self.write.is_none() && !self.host.is_empty(),
                            egui::Button::new("移除規則"),
                        )
                        .clicked()
                    {
                        self.save(tx, None);
                    }
                    ui.label(&self.message);
                });
                ui.separator();
                ui.heading("已儲存的規則");
                if self.rules.is_empty() {
                    ui.weak("尚未設定網站規則");
                }
                for (host, rule) in &self.rules {
                    let limit = if matches!(rule.mode, DownloadMode::Fixed | DownloadMode::Capped) {
                        format!(" {} 路", rule.limit)
                    } else {
                        String::new()
                    };
                    let rate = rule
                        .per_second
                        .map_or_else(|| "自動".into(), |n| format!("每秒最多 {n} 次"));
                    if ui
                        .selectable_label(
                            self.host == *host,
                            format!("{host}　{}{limit}　{rate}", rule.mode.label()),
                        )
                        .clicked()
                    {
                        self.host = host.clone();
                        self.edit = *rule;
                        self.message.clear();
                    }
                }
                ui.separator();
                ui.horizontal_wrapped(|ui| {
                    ui.heading("最近七日測速及限流");
                    if ui.button("重新整理").clicked() {
                        self.open(tx);
                    }
                    if ui
                        .button("清除歷史")
                        .on_hover_text("保留網站規則、下載進度及有效等待期限")
                        .clicked()
                    {
                        let _ = tx.send(EngineCommand::ClearSpeedHistory);
                        self.open(tx);
                    }
                });
                if self.history.is_empty() {
                    ui.weak("尚無紀錄");
                }
                for row in &self.history {
                    ui.label(row);
                }
            });
        self.open = open;
    }
}
