//! The words on the add-on's card, in the language of Backtracking's windows. What MCP clients
//! and the log get is English.

use std::fmt::Display;
use std::path::Path;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Language {
    English,
    TraditionalChinese,
}

impl Language {
    /// `tag` is what Backtracking calls it. One without words here reads English.
    pub fn from_tag(tag: &str) -> Self {
        match tag {
            "zh-Hant" => Self::TraditionalChinese,
            _ => Self::English,
        }
    }

    fn pick<T>(self, english: T, chinese: T) -> T {
        match self {
            Self::English => english,
            Self::TraditionalChinese => chinese,
        }
    }

    pub fn port(self) -> &'static str {
        self.pick("Port on 127.0.0.1", "127.0.0.1 的連接埠")
    }

    pub fn port_help(self) -> &'static str {
        self.pick(
            "0 picks a free port at each start. Clients started with --stdio find the port by \
             themselves; only clients given the http:// address need it to stay the same.",
            "0 表示每次啟動時自動選擇可用的連接埠。以 --stdio 啟動的用戶端會自己找到連接埠，只有使用 \
             http:// 位址的用戶端需要它保持不變。",
        )
    }

    pub fn copy_code(self) -> &'static str {
        self.pick("Copy Claude Code command", "複製 Claude Code 指令")
    }

    pub fn copy_desktop(self) -> &'static str {
        self.pick("Copy Claude Desktop entry", "複製 Claude Desktop 設定")
    }

    pub fn show_details(self) -> &'static str {
        self.pick("Show connection details", "顯示連線資訊")
    }

    pub fn copy_http(self) -> &'static str {
        self.pick("Copy HTTP command with token", "複製含權杖的 HTTP 指令")
    }

    pub fn new_token(self) -> &'static str {
        self.pick("New token", "產生新權杖")
    }

    pub fn details(self, url: &str, token: &str) -> String {
        self.pick(
            format!(
                "Address {url} with the header Authorization: Bearer {token} . Clients started \
                 with --stdio need neither. Shown for 2 minutes."
            ),
            format!(
                "位址 {url}，標頭 Authorization: Bearer {token} 。以 --stdio \
                 啟動的用戶端兩者都不需要。顯示 2 分鐘。"
            ),
        )
    }

    /// `reason` is why the server is not on `port`.
    pub fn other_port(self, port: u16, reason: &str, url: &str) -> String {
        self.pick(
            format!(
                "Port {port} could not be used ({reason}), so another one was taken. MCP server \
                 running at {url}."
            ),
            format!("無法使用連接埠 {port}（{reason}），已改用其他連接埠。MCP 伺服器位於 {url}。"),
        )
    }

    pub fn not_allowed(self, url: &str) -> String {
        self.pick(
            format!(
                "MCP server running at {url}. Clients can connect but cannot act until you \
                 switch on \"Let this add-on control Backtracking\" below."
            ),
            format!(
                "MCP 伺服器位於 {url}。用戶端可以連線，但要等你開啟下方的「允許此附加元件控制 \
                 Backtracking」才能操作。"
            ),
        )
    }

    pub fn ready(self, url: &str, program: &Path) -> String {
        let program = program.display();
        self.pick(
            format!(
                "MCP server running at {url}. To connect a client, press {}, or have it start: \
                 \"{program}\" --stdio",
                self.copy_code()
            ),
            format!(
                "MCP 伺服器位於 {url}。若要連接用戶端，請按「{}」，或讓它啟動：\"{program}\" --stdio",
                self.copy_code()
            ),
        )
    }

    /// The same without the program, which the buttons carry.
    pub fn ready_with_buttons(self, url: &str) -> String {
        let (code, desktop) = (self.copy_code(), self.copy_desktop());
        self.pick(
            format!("MCP server running at {url}. To connect a client, press {code} or {desktop}."),
            format!("MCP 伺服器位於 {url}。若要連接用戶端，請按「{code}」或「{desktop}」。"),
        )
    }

    pub fn copied_code(self, line: &str) -> String {
        self.pick(
            format!("Copied for a terminal: {line}"),
            format!("已複製，可貼到終端機執行：{line}"),
        )
    }

    pub fn copied_desktop(self) -> &'static str {
        self.pick(
            "Copied the mcpServers entry for claude_desktop_config.json (Claude Desktop: \
             Settings > Developer > Edit Config).",
            "已複製 claude_desktop_config.json 的 mcpServers 項目（Claude Desktop：Settings > \
             Developer > Edit Config）。",
        )
    }

    pub fn copied_http(self) -> &'static str {
        self.pick(
            "Copied a Claude Code command for the HTTP address, with the token. Keep it private.",
            "已複製使用 HTTP 位址的 Claude Code 指令，其中含有權杖，請勿公開。",
        )
    }

    pub fn made_token(self) -> &'static str {
        self.pick(
            "Made a new token. HTTP clients set up with the old one need the new one; clients \
             started with --stdio pick it up by themselves.",
            "已產生新權杖。以舊權杖設定的 HTTP 用戶端要改用新的；以 --stdio \
             啟動的用戶端會自動取得。",
        )
    }

    pub fn no_token(self, reason: impl Display) -> String {
        self.pick(
            format!("No new token: {reason}"),
            format!("無法產生新權杖：{reason}"),
        )
    }

    pub fn not_copied(self, reason: impl Display) -> String {
        self.pick(
            format!("Could not copy: {reason}"),
            format!("無法複製：{reason}"),
        )
    }

    pub fn no_connection_file(self, reason: impl Display) -> String {
        self.pick(
            format!("Could not write the connection file: {reason}"),
            format!("無法寫入連線檔案：{reason}"),
        )
    }

    pub fn no_server(self, reason: impl Display) -> String {
        self.pick(
            format!("Could not serve on 127.0.0.1: {reason}"),
            format!("無法在 127.0.0.1 上提供服務：{reason}"),
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The hint names a switch of Backtracking itself, which has to be found under that name.
    #[test]
    fn the_switch_is_called_what_backtracking_calls_it() {
        let words = include_str!("../../../crates/backtracking-ui/text/zh-Hant.strings");
        let line = words
            .lines()
            .find(|line| line.starts_with("\"Let this add-on control Backtracking"))
            .unwrap();
        let (english, chinese) = line.split_once("\" = \"").unwrap();
        for (language, name, quotes) in [
            (Language::English, &english[1..], ('"', '"')),
            (Language::TraditionalChinese, chinese, ('「', '」')),
        ] {
            let hint = language.not_allowed("http://127.0.0.1:1/mcp");
            let named = hint.split(quotes.0).nth(1).unwrap();
            let named = named.split(quotes.1).next().unwrap();
            assert!(name.starts_with(named), "{named} is not {name}");
        }
    }
}
