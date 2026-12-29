//! The commands that drive an app. They double as the daemon's request format,
//! so each is defined once.

use std::fmt::Write as _;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use anyhow::{bail, Context as _, Result};
use clap::{Args, Subcommand, ValueEnum};
use serde::{Deserialize, Serialize};
use tokio::sync::Mutex;
use tokio_util::sync::CancellationToken;
use waydriver::atspi::ElementInfo;
use waydriver::{Locator, PointerAxis, PointerButton, SelectBy, Session};

use crate::session::SessionDir;

/// Backstop for a single operation once its element is ready, so that a stuck
/// app or compositor can't block a command forever.
const OP_TIMEOUT: Duration = Duration::from_secs(30);

/// How long an action may still look for an element we just saw.
const RECHECK_TIMEOUT: Duration = Duration::from_secs(1);

#[derive(Debug, Clone, Serialize, Deserialize, Subcommand)]
#[serde(rename_all = "snake_case")]
pub enum Action {
    /// Print the accessibility tree as XML
    Tree,
    /// Print the elements that match right now, as JSON
    ///
    /// Doesn't wait. Each match has an `xpath` that selects only that one.
    Query { xpath: String },
    /// Wait until an element is visible, or for another condition
    ///
    /// Waits as long as --timeout says, 5 seconds by default.
    Wait(WaitArgs),
    /// Print an element's text
    Text { xpath: String },
    /// Print the value and range of a slider, scroll bar or similar, as JSON
    Value { xpath: String },
    /// Save a screenshot of the screen, or of one element, and print its path
    Screenshot {
        xpath: Option<String>,
        /// Where to save it, instead of in the session directory
        #[arg(short, long, value_name = "FILE")]
        #[serde(skip)]
        output: Option<PathBuf>,
    },
    /// Click an element, through accessibility where the element supports it
    Click { xpath: String },
    /// Double-click an element with the mouse
    DoubleClick { xpath: String },
    /// Right-click an element with the mouse
    RightClick { xpath: String },
    /// Move the mouse over an element
    Hover { xpath: String },
    /// Drag an element onto another one
    Drag { from: String, to: String },
    /// Turn the mouse wheel over an element
    Scroll {
        xpath: String,
        /// Wheel steps; positive is down or right
        #[arg(allow_negative_numbers = true)]
        steps: i32,
        #[arg(long)]
        horizontal: bool,
    },
    /// Give an element keyboard focus
    Focus { xpath: String },
    /// Replace the text of an element directly
    SetText { xpath: String, text: String },
    /// Replace the text of an element by typing
    ///
    /// Slower than set-text, but works in text fields that don't support it.
    Fill { xpath: String, text: String },
    /// Choose an option of a dropdown or list by its label
    Select {
        xpath: String,
        option: String,
        /// Treat OPTION as a position, counted from 0
        #[arg(long)]
        index: bool,
    },
    /// Type text into whatever has keyboard focus
    Type { text: String },
    /// Press a key or a combination, such as Return or Ctrl+Shift+S
    Press { keys: String },
    /// Move the mouse to a position on the screen
    MoveMouse {
        #[arg(allow_negative_numbers = true)]
        x: f64,
        #[arg(allow_negative_numbers = true)]
        y: f64,
        /// Move by this much instead
        #[arg(long)]
        relative: bool,
    },
    /// Click wherever the mouse is
    ClickMouse {
        #[arg(long, value_enum, default_value_t = Button::Left)]
        button: Button,
    },
    /// List the app's GTK actions
    ListActions,
    /// Run a GTK action, such as app.quit or win.section::adw
    ///
    /// Reaches menu items that aren't in the accessibility tree.
    Activate { action: String },
    /// Change a GSettings key while the app is running
    SetSetting {
        schema: String,
        key: String,
        /// In GVariant text form, so strings need quotes of their own: "'dark'"
        value: String,
    },
}

#[derive(Debug, Clone, Serialize, Deserialize, Args)]
pub struct WaitArgs {
    xpath: String,
    /// Wait until no match is visible
    #[arg(long, group = "condition")]
    hidden: bool,
    /// Wait until a match is visible and can be used
    #[arg(long, group = "condition")]
    enabled: bool,
    /// Wait until there are exactly N matches, visible or not
    #[arg(long, group = "condition", value_name = "N")]
    count: Option<usize>,
    /// Wait until the element's text contains this
    #[arg(long, group = "condition", value_name = "TEXT")]
    text: Option<String>,
}

impl Action {
    /// Wait until some window has the keyboard focus.
    pub fn wait_for_focus() -> Self {
        Self::Wait(WaitArgs {
            xpath: "//*[@active='true']".into(),
            hidden: false,
            enabled: false,
            count: None,
            text: None,
        })
    }
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, ValueEnum)]
#[serde(rename_all = "snake_case")]
pub enum Button {
    Left,
    Middle,
    Right,
}

impl From<Button> for PointerButton {
    fn from(button: Button) -> Self {
        match button {
            Button::Left => PointerButton::Left,
            Button::Middle => PointerButton::Middle,
            Button::Right => PointerButton::Right,
        }
    }
}

/// What an element needs before an action can use it.
#[derive(Clone, Copy, PartialEq)]
enum Need {
    Exists,
    Visible,
    Enabled,
}

pub struct Context<'a> {
    pub session: &'a Arc<Session>,
    pub dir: &'a SessionDir,
    pub input: &'a Mutex<()>,
    pub cancel: &'a CancellationToken,
    /// Cancelled once the session is over.
    pub ended: &'a CancellationToken,
    pub timeout: Duration,
}

impl Context<'_> {
    /// Run something that only observes. It can be dropped at any point.
    async fn read<T>(&self, work: impl std::future::Future<Output = Result<T>>) -> Result<T> {
        tokio::select! {
            result = work => result,
            _ = self.cancel.cancelled() => bail!("cancelled"),
            _ = self.ended.cancelled() => bail!("the session has ended"),
        }
    }

    /// Run something that sends input. Once begun it isn't cancelled, since
    /// stopping halfway would leave a key or button held down.
    ///
    /// The input may well close the app, as a click on "Quit" does. It did its
    /// job then, even if the connection went away under it.
    async fn act(
        &self,
        budget: Duration,
        work: impl std::future::Future<Output = waydriver::Result<()>>,
    ) -> Result<String> {
        let _input = self.read(async { Ok(self.input.lock().await) }).await?;
        let result = tokio::select! {
            result = bounded(budget, work) => result,
            _ = self.ended.cancelled() => Ok(()),
        };
        if let Err(e) = result {
            if self.dir.ended_just_now().await.is_none() {
                return Err(e);
            }
        }
        Ok(String::new())
    }

    /// Wait for the one element `xpath` selects, and return its locator.
    ///
    /// Kept apart from the action itself so that a client that goes away while
    /// waiting never causes a late click.
    async fn element(&self, xpath: &str, need: Need) -> Result<Locator> {
        let locator = self.session.locate(xpath);
        let patient = locator.with_timeout(self.timeout);
        let ready = patient.wait_until(|matches| match matches {
            [] => false,
            [only] => satisfies(only, need),
            // Let the action itself report the ambiguity.
            _ => true,
        });
        match self.read(async { Ok(ready.await) }).await? {
            Ok(_) => Ok(locator.with_timeout(RECHECK_TIMEOUT)),
            Err(waydriver::Error::Timeout(_)) => {
                let matches = self
                    .read(async { Ok(locator.inspect_all().await?) })
                    .await?;
                bail!(not_ready(xpath, need, &matches, self.timeout))
            }
            Err(e) => Err(e.into()),
        }
    }
}

async fn bounded<T>(
    budget: Duration,
    work: impl std::future::Future<Output = waydriver::Result<T>>,
) -> Result<T> {
    match tokio::time::timeout(budget, work).await {
        Ok(result) => Ok(result?),
        Err(_) => bail!("no result after {}s", budget.as_secs()),
    }
}

fn has_state(element: &ElementInfo, state: &str) -> bool {
    element.states.iter().any(|s| s == state)
}

/// Toolkits report "usable" as either of two states.
fn is_enabled(element: &ElementInfo) -> bool {
    has_state(element, "enabled") || has_state(element, "sensitive")
}

fn satisfies(element: &ElementInfo, need: Need) -> bool {
    let visible = has_state(element, "showing");
    match need {
        Need::Exists => true,
        Need::Visible => visible,
        Need::Enabled => visible && is_enabled(element),
    }
}

fn not_ready(xpath: &str, need: Need, matches: &[ElementInfo], waited: Duration) -> String {
    let problem = match matches {
        [] => "nothing matches",
        [only] if need != Need::Exists && !satisfies(only, Need::Visible) => "not visible:",
        _ => "not enabled:",
    };
    format!("{problem} {xpath} (waited {waited:?})")
}

impl Action {
    /// Returns what to print, which for most actions is nothing.
    pub async fn run(&self, cx: &Context<'_>) -> Result<String> {
        let session = cx.session;
        match self {
            Action::Tree => cx.read(bounded(OP_TIMEOUT, session.dump_tree())).await,
            Action::Query { xpath } => {
                let locator = session.locate(xpath);
                let matches = cx.read(bounded(OP_TIMEOUT, locator.inspect_all())).await?;
                Ok(serde_json::to_string_pretty(&matches_json(
                    xpath, &matches,
                ))?)
            }
            Action::Wait(args) => args.run(cx).await,
            Action::Text { xpath } => {
                let element = cx.element(xpath, Need::Exists).await?;
                cx.read(bounded(OP_TIMEOUT, element.text())).await
            }
            Action::Value { xpath } => {
                let element = cx.element(xpath, Need::Exists).await?;
                let value = cx.read(bounded(OP_TIMEOUT, element.value())).await?;
                Ok(serde_json::to_string_pretty(&serde_json::json!({
                    "current": value.current,
                    "minimum": value.minimum,
                    "maximum": value.maximum,
                    "minimum_increment": value.minimum_increment,
                }))?)
            }
            Action::Screenshot { xpath, .. } => {
                let png = match xpath {
                    Some(xpath) => {
                        let element = cx.element(xpath, Need::Visible).await?;
                        cx.read(bounded(OP_TIMEOUT, element.screenshot())).await?
                    }
                    None => {
                        cx.read(bounded(OP_TIMEOUT, session.take_screenshot()))
                            .await?
                    }
                };
                let path = save_screenshot(&cx.dir.screenshots(), &png)?;
                Ok(path.to_string_lossy().into_owned())
            }
            Action::Click { xpath } => {
                let element = cx.element(xpath, Need::Enabled).await?;
                cx.act(OP_TIMEOUT, element.click()).await
            }
            Action::DoubleClick { xpath } => {
                let element = cx.element(xpath, Need::Enabled).await?;
                cx.act(OP_TIMEOUT, element.double_click()).await
            }
            Action::RightClick { xpath } => {
                let element = cx.element(xpath, Need::Enabled).await?;
                cx.act(OP_TIMEOUT, element.right_click()).await
            }
            Action::Hover { xpath } => {
                let element = cx.element(xpath, Need::Enabled).await?;
                cx.act(OP_TIMEOUT, element.hover()).await
            }
            Action::Drag { from, to } => {
                let from = cx.element(from, Need::Enabled).await?;
                let to = cx.element(to, Need::Enabled).await?;
                cx.act(OP_TIMEOUT, from.drag_to(&to)).await
            }
            Action::Scroll {
                xpath,
                steps,
                horizontal,
            } => {
                let element = cx.element(xpath, Need::Visible).await?;
                let axis = if *horizontal {
                    PointerAxis::Horizontal
                } else {
                    PointerAxis::Vertical
                };
                cx.act(OP_TIMEOUT, element.scroll(axis, *steps)).await
            }
            Action::Focus { xpath } => {
                let element = cx.element(xpath, Need::Visible).await?;
                cx.act(OP_TIMEOUT, element.focus()).await
            }
            Action::SetText { xpath, text } => {
                let element = cx.element(xpath, Need::Enabled).await?;
                cx.act(OP_TIMEOUT, element.set_text(text)).await
            }
            Action::Fill { xpath, text } => {
                let element = cx.element(xpath, Need::Enabled).await?;
                cx.act(typing_budget(text), element.fill(text)).await
            }
            Action::Select {
                xpath,
                option,
                index,
            } => {
                let by = if *index {
                    let index = option.parse();
                    SelectBy::Index(index.with_context(|| format!("invalid position {option:?}"))?)
                } else {
                    SelectBy::Label(option)
                };
                let element = cx.element(xpath, Need::Enabled).await?;
                cx.act(OP_TIMEOUT, element.select_option(by)).await
            }
            Action::Type { text } => cx.act(typing_budget(text), session.type_text(text)).await,
            Action::Press { keys } => cx.act(OP_TIMEOUT, session.press_chord(keys)).await,
            Action::MoveMouse { x, y, relative } => {
                if *relative {
                    cx.act(OP_TIMEOUT, session.pointer_motion_relative(*x, *y))
                        .await
                } else {
                    cx.act(OP_TIMEOUT, session.pointer_motion_absolute(*x, *y))
                        .await
                }
            }
            Action::ClickMouse { button } => {
                cx.act(OP_TIMEOUT, session.pointer_button((*button).into()))
                    .await
            }
            Action::ListActions => {
                let actions = cx.read(bounded(OP_TIMEOUT, session.list_actions())).await?;
                Ok(actions.join("\n"))
            }
            Action::Activate { action } => {
                cx.act(OP_TIMEOUT, session.activate_action(action)).await
            }
            Action::SetSetting { schema, key, value } => {
                cx.act(OP_TIMEOUT, session.set_setting(schema, key, value))
                    .await
            }
        }
    }
}

/// Typing takes time per character, and a long text isn't a stuck session.
fn typing_budget(text: &str) -> Duration {
    OP_TIMEOUT + Duration::from_millis(100) * text.chars().count() as u32
}

impl WaitArgs {
    async fn run(&self, cx: &Context<'_>) -> Result<String> {
        let locator = cx.session.locate(&self.xpath).with_timeout(cx.timeout);
        let visible = |e: &ElementInfo| has_state(e, "showing");
        cx.read(async {
            if let Some(text) = &self.text {
                locator.wait_for_text(|t| t.contains(text)).await?;
            } else {
                locator
                    .wait_until(|matches| match self.count {
                        Some(count) => matches.len() == count,
                        None if self.hidden => !matches.iter().any(visible),
                        None if self.enabled => matches.iter().any(|e| visible(e) && is_enabled(e)),
                        None => matches.iter().any(visible),
                    })
                    .await?;
            }
            Ok(String::new())
        })
        .await
    }
}

/// Write to the first free `N.png`.
fn save_screenshot(dir: &Path, png: &[u8]) -> Result<PathBuf> {
    std::fs::create_dir_all(dir)?;
    for n in 1.. {
        let path = dir.join(format!("{n}.png"));
        match std::fs::File::create_new(&path) {
            Ok(mut file) => {
                std::io::Write::write_all(&mut file, png)?;
                return Ok(path);
            }
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {}
            Err(e) => return Err(e).with_context(|| format!("create {}", path.display())),
        }
    }
    unreachable!("ran out of numbers")
}

/// Same shape as the MCP server's `query` result.
fn matches_json(xpath: &str, matches: &[ElementInfo]) -> serde_json::Value {
    let mut out = Vec::new();
    for (i, m) in matches.iter().enumerate() {
        let mut pinned = String::new();
        let _ = write!(pinned, "({xpath})[{}]", i + 1);
        let mut json = serde_json::json!({
            "xpath": pinned,
            "role": m.role,
            "name": m.name,
            "attributes": m.attributes,
            "states": m.states,
        });
        if let Some(role) = &m.role_raw {
            json["role_raw"] = role.as_str().into();
        }
        if let Some(description) = &m.description {
            json["description"] = description.as_str().into();
        }
        if let Some(b) = m.bounds {
            json["bounds"] =
                serde_json::json!({"x": b.x, "y": b.y, "width": b.width, "height": b.height});
        }
        out.push(json);
    }
    out.into()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn screenshots_get_the_next_free_number() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().join("screenshots");
        assert_eq!(save_screenshot(&dir, b"a").unwrap(), dir.join("1.png"));
        assert_eq!(save_screenshot(&dir, b"b").unwrap(), dir.join("2.png"));
        assert_eq!(std::fs::read(dir.join("1.png")).unwrap(), b"a");
    }

    fn element(states: &[&str]) -> ElementInfo {
        ElementInfo {
            ref_: (String::new(), String::new()),
            role: "Button".into(),
            role_raw: None,
            name: Some("ok".into()),
            description: None,
            attributes: Default::default(),
            states: states.iter().map(|s| s.to_string()).collect(),
            bounds: None,
        }
    }

    #[test]
    fn not_ready_names_the_missing_condition() {
        let explain =
            |need, matches: &[ElementInfo]| not_ready("//X", need, matches, Duration::from_secs(5));
        assert_eq!(
            explain(Need::Enabled, &[]),
            "nothing matches //X (waited 5s)"
        );
        assert_eq!(
            explain(Need::Enabled, &[element(&["enabled"])]),
            "not visible: //X (waited 5s)"
        );
        assert_eq!(
            explain(Need::Enabled, &[element(&["showing"])]),
            "not enabled: //X (waited 5s)"
        );
    }

    #[test]
    fn matches_are_pinned() {
        let json = matches_json("//Button", &[element(&[]), element(&[])]);
        assert_eq!(json[1]["xpath"], "(//Button)[2]");
        assert_eq!(json[1]["name"], "ok");
    }
}
