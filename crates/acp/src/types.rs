//! The payloads of the messages that `ap` uses, each with the members that
//! `ap` reads or writes, and no more.

use crate::fields::{Invalid, Members, Object, finite_number, number, string, strings, unsigned};
use extensions::json::Value;

/// Defines an enum whose variants ACP writes as fixed strings.
macro_rules! names {
    ($(#[$meta:meta])* $name:ident { $($(#[$doc:meta])* $variant:ident = $text:literal,)* }) => {
        $(#[$meta])*
        #[derive(Clone, Copy, Debug, PartialEq, Eq)]
        pub enum $name {
            $($(#[$doc])* $variant,)*
        }

        impl $name {
            pub const ALL: &[Self] = &[$(Self::$variant,)*];

            /// The string that ACP writes for this.
            pub fn name(self) -> &'static str {
                match self {
                    $(Self::$variant => $text,)*
                }
            }

            pub fn from_name(name: &str) -> Option<Self> {
                Self::ALL.iter().copied().find(|known| known.name() == name)
            }
        }

        impl From<$name> for Value {
            fn from(value: $name) -> Value {
                string(value.name())
            }
        }
    };
}
pub(crate) use names;

names! {
    /// Why a turn ended.
    StopReason {
        EndTurn = "end_turn",
        MaxTokens = "max_tokens",
        MaxTurnRequests = "max_turn_requests",
        Refusal = "refusal",
        Cancelled = "cancelled",
    }
}

names! {
    /// What a tool call does.
    ToolKind {
        Read = "read",
        Edit = "edit",
        Delete = "delete",
        Move = "move",
        Search = "search",
        Execute = "execute",
        Think = "think",
        Fetch = "fetch",
        SwitchMode = "switch_mode",
        Other = "other",
    }
}

names! {
    /// How far a tool call has gone.
    ToolStatus {
        Pending = "pending",
        InProgress = "in_progress",
        Completed = "completed",
        Failed = "failed",
    }
}

names! {
    Priority {
        High = "high",
        Medium = "medium",
        Low = "low",
    }
}

names! {
    /// How far an entry of a plan has gone.
    PlanStatus {
        Pending = "pending",
        InProgress = "in_progress",
        Completed = "completed",
    }
}

names! {
    /// What choosing a permission option means.
    OptionKind {
        AllowOnce = "allow_once",
        AllowAlways = "allow_always",
        RejectOnce = "reject_once",
        RejectAlways = "reject_always",
    }
}

/// One of ACP's content blocks: text, a link to a file, or a file that the
/// client put in the message. `ap` offers no images and no sound, so a block
/// of either is refused, except in a tool call, which is read without it.
#[derive(Clone, Debug, PartialEq)]
pub enum Content {
    Text(String),
    Link {
        uri: String,
        name: String,
        mime_type: Option<String>,
        size: Option<i64>,
    },
    Resource(Resource),
}

/// A file inside a content block, as text or as base64.
#[derive(Clone, Debug, PartialEq)]
pub enum Resource {
    Text {
        uri: String,
        text: String,
        mime_type: Option<String>,
    },
    Blob {
        uri: String,
        blob: String,
        mime_type: Option<String>,
    },
}

impl Content {
    pub(crate) fn read(value: &Value, path: &str) -> Result<Content, Invalid> {
        let block = Object::new(value, path)?;
        let kind = block.string("type")?;
        Content::of_kind(&kind, &block)?
            .ok_or_else(|| Invalid(format!("{} can't be {kind:?}", block.path("type"))))
    }

    /// `block`, whose type is `kind`, or `None` for one that isn't among
    /// [`Content`]'s.
    fn of_kind(kind: &str, block: &Object) -> Result<Option<Content>, Invalid> {
        Ok(Some(match kind {
            "text" => Content::Text(block.string("text")?),
            "resource_link" => Content::Link {
                uri: block.string("uri")?,
                name: block.string("name")?,
                mime_type: block.optional_string("mimeType")?,
                size: block.optional_integer("size", i64::MIN, i64::MAX)?,
            },
            "resource" => {
                let resource = block.object("resource")?;
                let uri = resource.string("uri")?;
                let mime_type = resource.optional_string("mimeType")?;
                Content::Resource(match resource.optional_string("text")? {
                    Some(text) => Resource::Text {
                        uri,
                        text,
                        mime_type,
                    },
                    None => Resource::Blob {
                        uri,
                        blob: resource.string("blob")?,
                        mime_type,
                    },
                })
            }
            _ => return Ok(None),
        }))
    }

    pub(crate) fn value(&self) -> Value {
        match self {
            Content::Text(text) => Members::new()
                .with("type", string("text"))
                .with("text", string(text)),
            Content::Link {
                uri,
                name,
                mime_type,
                size,
            } => Members::new()
                .with("type", string("resource_link"))
                .with("uri", string(uri))
                .with("name", string(name))
                .maybe("mimeType", mime_type.as_deref().map(string))
                .maybe("size", size.map(number)),
            Content::Resource(resource) => {
                let (uri, mime_type, member) = match resource {
                    Resource::Text {
                        uri,
                        text,
                        mime_type,
                    } => (uri, mime_type, ("text", text)),
                    Resource::Blob {
                        uri,
                        blob,
                        mime_type,
                    } => (uri, mime_type, ("blob", blob)),
                };
                let resource = Members::new()
                    .with("uri", string(uri))
                    .maybe("mimeType", mime_type.as_deref().map(string))
                    .with(member.0, string(member.1));
                Members::new()
                    .with("type", string("resource"))
                    .with("resource", resource)
            }
        }
        .into()
    }
}

/// What a tool call shows: content, or a change to a file. A tool call is
/// read without anything else that it has, such as an image or a terminal, so
/// that its status is still read.
#[derive(Clone, Debug, PartialEq)]
pub enum ToolContent {
    Content(Content),
    Diff {
        path: String,
        old_text: Option<String>,
        new_text: String,
    },
}

impl ToolContent {
    fn read(value: &Value, path: &str) -> Result<Option<ToolContent>, Invalid> {
        let content = Object::new(value, path)?;
        Ok(match content.string("type")?.as_str() {
            "content" => {
                let block = content.object("content")?;
                Content::of_kind(&block.string("type")?, &block)?.map(ToolContent::Content)
            }
            "diff" => Some(ToolContent::Diff {
                path: content.string("path")?,
                old_text: content.optional_string("oldText")?,
                new_text: content.string("newText")?,
            }),
            _ => None,
        })
    }

    fn value(&self) -> Value {
        match self {
            ToolContent::Content(content) => Members::new()
                .with("type", string("content"))
                .with("content", content.value()),
            ToolContent::Diff {
                path,
                old_text,
                new_text,
            } => Members::new()
                .with("type", string("diff"))
                .with("path", string(path))
                .maybe("oldText", old_text.as_deref().map(string))
                .with("newText", string(new_text)),
        }
        .into()
    }
}

/// A file that a tool call reads or changes, and the line in it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Location {
    pub path: String,
    pub line: Option<u32>,
}

impl Location {
    fn read(value: &Value, path: &str) -> Result<Location, Invalid> {
        let location = Object::new(value, path)?;
        Ok(Location {
            path: location.string("path")?,
            line: (location.optional_integer("line", 0, u32::MAX.into())?).map(|line| line as u32),
        })
    }

    fn value(&self) -> Value {
        Members::new()
            .with("path", string(&self.path))
            .maybe("line", self.line.map(|line| number(line.into())))
            .into()
    }
}

/// A tool call that a turn starts. ACP's defaults stand for a kind or a
/// status that it leaves out.
#[derive(Clone, Debug, PartialEq)]
pub struct ToolCall {
    pub id: String,
    pub title: String,
    pub kind: ToolKind,
    pub status: ToolStatus,
    pub content: Vec<ToolContent>,
    pub locations: Vec<Location>,
    pub raw_input: Option<Value>,
    pub raw_output: Option<Value>,
}

/// What changed in a tool call, or the tool call that a permission request
/// is about. A member that is `None` is unchanged.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct ToolCallUpdate {
    pub id: String,
    pub title: Option<String>,
    pub kind: Option<ToolKind>,
    pub status: Option<ToolStatus>,
    pub content: Option<Vec<ToolContent>>,
    pub locations: Option<Vec<Location>>,
    pub raw_input: Option<Value>,
    pub raw_output: Option<Value>,
}

impl ToolCall {
    fn read(call: &Object) -> Result<ToolCall, Invalid> {
        let update = ToolCallUpdate::read(call)?;
        Ok(ToolCall {
            title: (update.title)
                .ok_or_else(|| Invalid(format!("{} is missing", call.path("title"))))?,
            id: update.id,
            kind: update.kind.unwrap_or(ToolKind::Other),
            status: update.status.unwrap_or(ToolStatus::Pending),
            content: update.content.unwrap_or_default(),
            locations: update.locations.unwrap_or_default(),
            raw_input: update.raw_input,
            raw_output: update.raw_output,
        })
    }

    fn members(&self) -> Members {
        ToolCallUpdate {
            id: self.id.clone(),
            title: Some(self.title.clone()),
            kind: Some(self.kind),
            status: Some(self.status),
            content: Some(self.content.clone()),
            locations: Some(self.locations.clone()),
            raw_input: self.raw_input.clone(),
            raw_output: self.raw_output.clone(),
        }
        .members()
    }
}

impl ToolCallUpdate {
    fn read(call: &Object) -> Result<ToolCallUpdate, Invalid> {
        Ok(ToolCallUpdate {
            id: call.string("toolCallId")?,
            title: call.optional_string("title")?,
            kind: call.optional_name("kind", ToolKind::from_name)?,
            status: call.optional_name("status", ToolStatus::from_name)?,
            content: (call.optional_each("content", ToolContent::read)?)
                .map(|content| content.into_iter().flatten().collect()),
            locations: call.optional_each("locations", Location::read)?,
            raw_input: call.get("rawInput").cloned(),
            raw_output: call.get("rawOutput").cloned(),
        })
    }

    fn members(&self) -> Members {
        Members::new()
            .with("toolCallId", string(&self.id))
            .maybe("title", self.title.as_deref().map(string))
            .maybe("kind", self.kind)
            .maybe("status", self.status)
            .maybe("content", values(&self.content, ToolContent::value))
            .maybe("locations", values(&self.locations, Location::value))
            .maybe("rawInput", self.raw_input.clone())
            .maybe("rawOutput", self.raw_output.clone())
    }
}

/// Each of `items`, as `value` writes it, in an array.
fn values<T>(items: &Option<Vec<T>>, value: fn(&T) -> Value) -> Option<Value> {
    (items.as_ref()).map(|items| Value::Array(items.iter().map(value).collect()))
}

/// One entry of a plan.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PlanEntry {
    pub content: String,
    pub priority: Priority,
    pub status: PlanStatus,
}

impl PlanEntry {
    fn read(value: &Value, path: &str) -> Result<PlanEntry, Invalid> {
        let entry = Object::new(value, path)?;
        Ok(PlanEntry {
            content: entry.string("content")?,
            priority: entry.name("priority", Priority::from_name)?,
            status: entry.name("status", PlanStatus::from_name)?,
        })
    }

    fn value(&self) -> Value {
        Members::new()
            .with("content", string(&self.content))
            .with("priority", self.priority)
            .with("status", self.status)
            .into()
    }
}

/// Context window and cumulative cost update (`usage_update`).
#[derive(Clone, Debug, PartialEq)]
pub struct UsageUpdate {
    pub used: u64,
    pub size: u64,
    pub cost: Option<Cost>,
}

/// Cumulative cost reported in a [`UsageUpdate`].
#[derive(Clone, Debug, PartialEq)]
pub struct Cost {
    pub amount: f64,
    pub currency: String,
}

impl Cost {
    fn read(value: &Value, path: &str) -> Result<Cost, Invalid> {
        let cost = Object::new(value, path)?;
        Ok(Cost {
            amount: cost.float("amount")?,
            currency: cost.string("currency")?,
        })
    }

    fn value(&self) -> Option<Value> {
        Some(
            Members::new()
                .with("amount", finite_number(self.amount)?)
                .with("currency", string(&self.currency))
                .into(),
        )
    }
}

impl UsageUpdate {
    fn read(update: &Object) -> Result<UsageUpdate, Invalid> {
        Ok(UsageUpdate {
            used: update.u64("used")?,
            size: update.u64("size")?,
            cost: update
                .get("cost")
                .map(|value| Cost::read(value, &update.path("cost")))
                .transpose()?,
        })
    }

    fn members(&self) -> Option<Members> {
        let cost = match &self.cost {
            Some(cost) => Some(cost.value()?),
            None => None,
        };
        Some(
            Members::new()
                .with("used", unsigned(self.used))
                .with("size", unsigned(self.size))
                .maybe("cost", cost),
        )
    }
}

/// A command that the harness offers, which a prompt's text runs as `/` and
/// its `name`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AvailableCommand {
    pub name: String,
    pub description: String,
    /// The `hint` of the command's `input`, which shows what to type after the
    /// name.
    pub hint: Option<String>,
}

impl AvailableCommand {
    fn read(value: &Value, path: &str) -> Result<AvailableCommand, Invalid> {
        let command = Object::new(value, path)?;
        Ok(AvailableCommand {
            name: command.string("name")?,
            description: command.string("description")?,
            hint: (command.optional_object("input")?)
                .map(|input| input.string("hint"))
                .transpose()?,
        })
    }

    fn value(&self) -> Value {
        let input = |hint: &String| Members::new().with("hint", string(hint));
        Members::new()
            .with("name", string(&self.name))
            .with("description", string(&self.description))
            .maybe("input", self.hint.as_ref().map(input))
            .into()
    }
}

/// What a turn reports as it happens, the harness's commands, and
/// `user_message_chunk` for `session/load` replay. Any other kind is refused.
#[derive(Clone, Debug, PartialEq)]
pub enum SessionUpdate {
    UserMessage(Content),
    AgentMessage(Content),
    AgentThought(Content),
    Plan(Vec<PlanEntry>),
    ToolCall(ToolCall),
    ToolCallUpdate(ToolCallUpdate),
    UsageUpdate(UsageUpdate),
    AvailableCommands(Vec<AvailableCommand>),
}

impl SessionUpdate {
    pub(crate) fn read(update: &Object) -> Result<SessionUpdate, Invalid> {
        let content = || {
            let path = update.path("content");
            let value =
                (update.get("content")).ok_or_else(|| Invalid(format!("{path} is missing")))?;
            Content::read(value, &path)
        };
        match update.string("sessionUpdate")?.as_str() {
            "user_message_chunk" => Ok(SessionUpdate::UserMessage(content()?)),
            "agent_message_chunk" => Ok(SessionUpdate::AgentMessage(content()?)),
            "agent_thought_chunk" => Ok(SessionUpdate::AgentThought(content()?)),
            "plan" => Ok(SessionUpdate::Plan(
                update.each("entries", PlanEntry::read)?,
            )),
            "tool_call" => Ok(SessionUpdate::ToolCall(ToolCall::read(update)?)),
            "tool_call_update" => Ok(SessionUpdate::ToolCallUpdate(ToolCallUpdate::read(update)?)),
            "usage_update" => Ok(SessionUpdate::UsageUpdate(UsageUpdate::read(update)?)),
            "available_commands_update" => Ok(SessionUpdate::AvailableCommands(
                update.each("availableCommands", AvailableCommand::read)?,
            )),
            kind => Err(Invalid(format!(
                "{} can't be {kind:?}",
                update.path("sessionUpdate")
            ))),
        }
    }

    pub(crate) fn value(&self) -> Option<Value> {
        let kind = |name| Members::new().with("sessionUpdate", string(name));
        let members = match self {
            SessionUpdate::UserMessage(content) => {
                kind("user_message_chunk").with("content", content.value())
            }
            SessionUpdate::AgentMessage(content) => {
                kind("agent_message_chunk").with("content", content.value())
            }
            SessionUpdate::AgentThought(content) => {
                kind("agent_thought_chunk").with("content", content.value())
            }
            SessionUpdate::Plan(entries) => kind("plan").with(
                "entries",
                Value::Array(entries.iter().map(PlanEntry::value).collect()),
            ),
            SessionUpdate::ToolCall(call) => kind("tool_call").extend(call.members()),
            SessionUpdate::ToolCallUpdate(call) => kind("tool_call_update").extend(call.members()),
            SessionUpdate::UsageUpdate(usage) => kind("usage_update").extend(usage.members()?),
            SessionUpdate::AvailableCommands(commands) => kind("available_commands_update").with(
                "availableCommands",
                Value::Array(commands.iter().map(AvailableCommand::value).collect()),
            ),
        };
        Some(members.into())
    }
}

/// One choice that a permission request offers.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PermissionOption {
    pub id: String,
    pub name: String,
    pub kind: OptionKind,
}

impl PermissionOption {
    fn read(value: &Value, path: &str) -> Result<PermissionOption, Invalid> {
        let option = Object::new(value, path)?;
        Ok(PermissionOption {
            id: option.string("optionId")?,
            name: option.string("name")?,
            kind: option.name("kind", OptionKind::from_name)?,
        })
    }

    fn value(&self) -> Value {
        Members::new()
            .with("optionId", string(&self.id))
            .with("name", string(&self.name))
            .with("kind", self.kind)
            .into()
    }
}

/// `session/request_permission`: a question about a tool call.
#[derive(Clone, Debug, PartialEq)]
pub struct RequestPermission {
    pub session_id: String,
    pub tool_call: ToolCallUpdate,
    pub options: Vec<PermissionOption>,
}

impl RequestPermission {
    pub(crate) fn read(params: &Object) -> Result<RequestPermission, Invalid> {
        Ok(RequestPermission {
            session_id: params.string("sessionId")?,
            tool_call: ToolCallUpdate::read(&params.object("toolCall")?)?,
            options: params.each("options", PermissionOption::read)?,
        })
    }

    pub(crate) fn value(&self) -> Value {
        Members::new()
            .with("sessionId", string(&self.session_id))
            .with("toolCall", self.tool_call.members())
            .with(
                "options",
                Value::Array(self.options.iter().map(PermissionOption::value).collect()),
            )
            .into()
    }
}

/// The answer to a permission request.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Outcome {
    Cancelled,
    Selected(String),
}

impl Outcome {
    pub(crate) fn read(result: &Object) -> Result<Outcome, Invalid> {
        let outcome = result.object("outcome")?;
        match outcome.string("outcome")?.as_str() {
            "cancelled" => Ok(Outcome::Cancelled),
            "selected" => Ok(Outcome::Selected(outcome.string("optionId")?)),
            other => Err(Invalid(format!(
                "{} can't be {other:?}",
                outcome.path("outcome")
            ))),
        }
    }

    pub(crate) fn value(&self) -> Value {
        let outcome = match self {
            Outcome::Cancelled => Members::new().with("outcome", string("cancelled")),
            Outcome::Selected(id) => Members::new()
                .with("outcome", string("selected"))
                .with("optionId", string(id)),
        };
        Members::new().with("outcome", outcome).into()
    }
}

/// What `ap` says it can do, in its answer to `initialize`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct AgentCapabilities {
    pub load_session: bool,
    pub image: bool,
    pub audio: bool,
    pub embedded_context: bool,
    pub mcp_http: bool,
    pub mcp_sse: bool,
    /// `session/list`.
    pub list: bool,
    /// `session/close`.
    pub close: bool,
    /// `_ap/agents`, which `ap/agents` in `_meta` names.
    pub ap_agents: bool,
    /// `_ap/runs`, which `ap/runs` in `_meta` names.
    pub ap_runs: bool,
}

impl AgentCapabilities {
    pub(crate) fn read(capabilities: Option<Object>) -> Result<AgentCapabilities, Invalid> {
        let Some(capabilities) = capabilities else {
            return Ok(AgentCapabilities::default());
        };
        let flag = |object: &Option<Object>, name| match object {
            Some(object) => Ok(object.optional_bool(name)?.unwrap_or(false)),
            None => Ok(false),
        };
        let prompt = capabilities.optional_object("promptCapabilities")?;
        let mcp = capabilities.optional_object("mcpCapabilities")?;
        let session = capabilities.optional_object("sessionCapabilities")?;
        let meta = capabilities.optional_object("_meta")?;
        let offered = |name| match &session {
            Some(session) => Ok(session.optional_object(name)?.is_some()),
            None => Ok(false),
        };
        Ok(AgentCapabilities {
            load_session: capabilities.optional_bool("loadSession")?.unwrap_or(false),
            image: flag(&prompt, "image")?,
            audio: flag(&prompt, "audio")?,
            embedded_context: flag(&prompt, "embeddedContext")?,
            mcp_http: flag(&mcp, "http")?,
            mcp_sse: flag(&mcp, "sse")?,
            list: offered("list")?,
            close: offered("close")?,
            ap_agents: flag(&meta, "ap/agents")?,
            ap_runs: flag(&meta, "ap/runs")?,
        })
    }

    pub(crate) fn value(&self) -> Value {
        let offered = |on: bool| on.then(Members::new);
        let meta = Members::new()
            .maybe("ap/agents", self.ap_agents.then_some(Value::Bool(true)))
            .maybe("ap/runs", self.ap_runs.then_some(Value::Bool(true)));
        Members::new()
            .with("loadSession", Value::Bool(self.load_session))
            .with(
                "promptCapabilities",
                Members::new()
                    .with("image", Value::Bool(self.image))
                    .with("audio", Value::Bool(self.audio))
                    .with("embeddedContext", Value::Bool(self.embedded_context)),
            )
            .with(
                "mcpCapabilities",
                Members::new()
                    .with("http", Value::Bool(self.mcp_http))
                    .with("sse", Value::Bool(self.mcp_sse)),
            )
            .with(
                "sessionCapabilities",
                Members::new()
                    .maybe("list", offered(self.list))
                    .maybe("close", offered(self.close)),
            )
            .maybe("_meta", (!meta.is_empty()).then_some(meta))
            .into()
    }
}

/// `session/new`, with the members of `_meta` that `ap` reads.
#[derive(Clone, Debug, PartialEq)]
pub struct NewSession {
    pub cwd: String,
    /// The client's MCP servers, as it sent them. `ap` starts none of them,
    /// so it checks only that each is an object with a name.
    pub mcp_servers: Vec<Value>,
    pub additional_directories: Vec<String>,
    pub system_prompt: Option<Value>,
    /// `ap/agent`: the agent to run.
    pub agent: Option<String>,
    /// `ap/network`: rules, each as `ap run --network` takes one.
    pub network: Vec<String>,
    /// `ap/share`: whether `cwd` is shared. Only `false` is written.
    pub share: bool,
}

fn mcp_server(value: &Value, path: &str) -> Result<Value, Invalid> {
    Object::new(value, path)?.string("name")?;
    Ok(value.clone())
}

fn optional_system_prompt(params: &Object) -> Result<Option<Value>, Invalid> {
    match params.get("systemPrompt") {
        Some(prompt) => {
            Object::new(prompt, &params.path("systemPrompt"))?;
            Ok(Some(prompt.clone()))
        }
        None => Ok(None),
    }
}

fn session_params(
    members: Members,
    cwd: &str,
    mcp_servers: &[Value],
    additional_directories: &[String],
    system_prompt: &Option<Value>,
) -> Members {
    members
        .with("cwd", string(cwd))
        .with("mcpServers", Value::Array(mcp_servers.to_vec()))
        .maybe(
            "additionalDirectories",
            (!additional_directories.is_empty()).then(|| strings(additional_directories)),
        )
        .maybe("systemPrompt", system_prompt.clone())
}

impl NewSession {
    pub(crate) fn read(params: &Object) -> Result<NewSession, Invalid> {
        let meta = params.optional_object("_meta")?;
        Ok(NewSession {
            cwd: params.string("cwd")?,
            mcp_servers: params.each("mcpServers", mcp_server)?,
            additional_directories: params.strings("additionalDirectories")?,
            system_prompt: optional_system_prompt(params)?,
            agent: meta
                .as_ref()
                .map(|meta| meta.optional_string("ap/agent"))
                .transpose()?
                .flatten(),
            network: meta
                .as_ref()
                .map(|meta| meta.strings("ap/network"))
                .transpose()?
                .unwrap_or_default(),
            share: meta
                .as_ref()
                .map(|meta| meta.optional_bool("ap/share"))
                .transpose()?
                .flatten()
                .unwrap_or(true),
        })
    }

    pub(crate) fn value(&self) -> Value {
        let meta = Members::new()
            .maybe("ap/agent", self.agent.as_deref().map(string))
            .maybe(
                "ap/network",
                (!self.network.is_empty()).then(|| strings(&self.network)),
            )
            .maybe("ap/share", (!self.share).then_some(Value::Bool(false)));
        session_params(
            Members::new(),
            &self.cwd,
            &self.mcp_servers,
            &self.additional_directories,
            &self.system_prompt,
        )
        .maybe("_meta", (!meta.is_empty()).then_some(meta))
        .into()
    }
}

/// `session/load`: asks a harness to load and replay an existing session.
#[derive(Clone, Debug, PartialEq)]
pub struct LoadSession {
    pub session_id: String,
    pub cwd: String,
    /// The client's MCP servers, as it sent them.
    pub mcp_servers: Vec<Value>,
    pub additional_directories: Vec<String>,
    pub system_prompt: Option<Value>,
}

impl LoadSession {
    pub(crate) fn read(params: &Object) -> Result<LoadSession, Invalid> {
        Ok(LoadSession {
            session_id: params.string("sessionId")?,
            cwd: params.string("cwd")?,
            mcp_servers: params.each("mcpServers", mcp_server)?,
            additional_directories: params.strings("additionalDirectories")?,
            system_prompt: optional_system_prompt(params)?,
        })
    }

    pub(crate) fn value(&self) -> Value {
        session_params(
            Members::new().with("sessionId", string(&self.session_id)),
            &self.cwd,
            &self.mcp_servers,
            &self.additional_directories,
            &self.system_prompt,
        )
        .into()
    }
}

/// An authentication method advertised in `initialize`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AuthMethod {
    pub id: String,
    pub name: String,
    pub description: Option<String>,
    /// Whether the harness marks this method as `type: "terminal"`, which ACP
    /// says a client must not pass to `authenticate`.
    pub terminal: bool,
}

impl AuthMethod {
    pub(crate) fn read(value: &Value, path: &str) -> Result<AuthMethod, Invalid> {
        let method = Object::new(value, path)?;
        let id = method.string("id")?;
        let name = method.string("name")?;
        let description = method.optional_string("description")?;
        let terminal = method.optional_string("type")?.as_deref() == Some("terminal");
        Ok(AuthMethod {
            id,
            name,
            description,
            terminal,
        })
    }

    pub(crate) fn value(&self) -> Value {
        Members::new()
            .with("id", string(&self.id))
            .with("name", string(&self.name))
            .maybe("description", self.description.as_deref().map(string))
            .maybe("type", self.terminal.then(|| string("terminal")))
            .into()
    }
}

/// The modes a session supports and the one currently active, as
/// `session/new` reports them.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SessionModeState {
    pub current_mode_id: String,
    pub available_modes: Vec<SessionMode>,
}

/// One mode a session can operate in.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SessionMode {
    pub id: String,
    pub name: String,
    pub description: Option<String>,
}

impl SessionModeState {
    pub(crate) fn read(state: &Object) -> Result<SessionModeState, Invalid> {
        Ok(SessionModeState {
            current_mode_id: state.string("currentModeId")?,
            available_modes: state.each("availableModes", SessionMode::read)?,
        })
    }

    pub(crate) fn value(&self) -> Value {
        Members::new()
            .with("currentModeId", string(&self.current_mode_id))
            .with(
                "availableModes",
                Value::Array(
                    self.available_modes
                        .iter()
                        .map(SessionMode::value)
                        .collect(),
                ),
            )
            .into()
    }
}

impl SessionMode {
    fn read(value: &Value, path: &str) -> Result<SessionMode, Invalid> {
        let mode = Object::new(value, path)?;
        Ok(SessionMode {
            id: mode.string("id")?,
            name: mode.string("name")?,
            description: mode.optional_string("description")?,
        })
    }

    fn value(&self) -> Value {
        Members::new()
            .with("id", string(&self.id))
            .with("name", string(&self.name))
            .maybe("description", self.description.as_deref().map(string))
            .into()
    }
}

/// The value sent in `session/set_config_option`: a select option's value ID
/// or a boolean toggle.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ConfigOptionValue {
    Select(String),
    Boolean(bool),
}

impl ConfigOptionValue {
    pub(crate) fn read(params: &Object) -> Result<ConfigOptionValue, Invalid> {
        match params.optional_string("type")?.as_deref() {
            Some("boolean") => Ok(ConfigOptionValue::Boolean(params.bool("value")?)),
            _ => Ok(ConfigOptionValue::Select(params.string("value")?)),
        }
    }

    pub(crate) fn members(&self) -> Members {
        match self {
            ConfigOptionValue::Select(value) => Members::new().with("value", string(value)),
            ConfigOptionValue::Boolean(value) => Members::new()
                .with("type", string("boolean"))
                .with("value", Value::Bool(*value)),
        }
    }
}

/// A session configuration option, as `session/new` reports it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ConfigOption {
    pub id: String,
    pub name: String,
    pub description: Option<String>,
    /// Optional semantic category, such as `"model"`, `"mode"`, or
    /// `"thought_level"`.
    pub category: Option<String>,
    pub kind: ConfigOptionKind,
}

/// The kind and current value of a [`ConfigOption`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ConfigOptionKind {
    Select {
        current_value: String,
        options: ConfigSelectOptions,
    },
    Boolean {
        current_value: bool,
    },
}

/// The selectable options of a [`ConfigOptionKind::Select`]: flat or grouped.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ConfigSelectOptions {
    Ungrouped(Vec<ConfigSelectOption>),
    Grouped(Vec<ConfigSelectGroup>),
}

/// One selectable value of a [`ConfigOptionKind::Select`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ConfigSelectOption {
    pub value: String,
    pub name: String,
    pub description: Option<String>,
}

/// A group of selectable values of a [`ConfigOptionKind::Select`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ConfigSelectGroup {
    pub group: String,
    pub name: String,
    pub options: Vec<ConfigSelectOption>,
}

impl ConfigOption {
    /// The current value of this option if its category is `"model"` and it is
    /// a `select` option.
    pub fn model(&self) -> Option<&str> {
        if self.category.as_deref() != Some("model") {
            return None;
        }
        match &self.kind {
            ConfigOptionKind::Select { current_value, .. } => Some(current_value.as_str()),
            ConfigOptionKind::Boolean { .. } => None,
        }
    }

    pub(crate) fn read(value: &Value, path: &str) -> Result<ConfigOption, Invalid> {
        let option = Object::new(value, path)?;
        let id = option.string("id")?;
        let name = option.string("name")?;
        let description = option.optional_string("description")?;
        let category = option.optional_string("category")?;
        let kind = match option.string("type")?.as_str() {
            "select" => ConfigOptionKind::Select {
                current_value: option.string("currentValue")?,
                options: ConfigSelectOptions::read(&option)?,
            },
            "boolean" => ConfigOptionKind::Boolean {
                current_value: option.bool("currentValue")?,
            },
            other => {
                return Err(Invalid(format!(
                    "{} can't be {other:?}",
                    option.path("type")
                )));
            }
        };
        Ok(ConfigOption {
            id,
            name,
            description,
            category,
            kind,
        })
    }

    pub(crate) fn value(&self) -> Value {
        let members = Members::new()
            .with("id", string(&self.id))
            .with("name", string(&self.name))
            .maybe("description", self.description.as_deref().map(string))
            .maybe("category", self.category.as_deref().map(string));
        match &self.kind {
            ConfigOptionKind::Select {
                current_value,
                options,
            } => members
                .with("type", string("select"))
                .with("currentValue", string(current_value))
                .with("options", options.value()),
            ConfigOptionKind::Boolean { current_value } => members
                .with("type", string("boolean"))
                .with("currentValue", Value::Bool(*current_value)),
        }
        .into()
    }
}

impl ConfigSelectOptions {
    fn read(parent: &Object) -> Result<ConfigSelectOptions, Invalid> {
        let grouped = parent
            .optional_array("options")?
            .and_then(|items| items.first())
            .and_then(|first| Object::new(first, "").ok())
            .is_some_and(|first| first.get("group").is_some());
        if grouped {
            Ok(ConfigSelectOptions::Grouped(
                parent.each("options", ConfigSelectGroup::read)?,
            ))
        } else {
            Ok(ConfigSelectOptions::Ungrouped(
                parent.each("options", ConfigSelectOption::read)?,
            ))
        }
    }

    fn value(&self) -> Value {
        match self {
            ConfigSelectOptions::Ungrouped(options) => {
                Value::Array(options.iter().map(ConfigSelectOption::value).collect())
            }
            ConfigSelectOptions::Grouped(groups) => {
                Value::Array(groups.iter().map(ConfigSelectGroup::value).collect())
            }
        }
    }
}

impl ConfigSelectOption {
    fn read(value: &Value, path: &str) -> Result<ConfigSelectOption, Invalid> {
        let option = Object::new(value, path)?;
        Ok(ConfigSelectOption {
            value: option.string("value")?,
            name: option.string("name")?,
            description: option.optional_string("description")?,
        })
    }

    fn value(&self) -> Value {
        Members::new()
            .with("value", string(&self.value))
            .with("name", string(&self.name))
            .maybe("description", self.description.as_deref().map(string))
            .into()
    }
}

impl ConfigSelectGroup {
    fn read(value: &Value, path: &str) -> Result<ConfigSelectGroup, Invalid> {
        let group = Object::new(value, path)?;
        Ok(ConfigSelectGroup {
            group: group.string("group")?,
            name: group.string("name")?,
            options: group.each("options", ConfigSelectOption::read)?,
        })
    }

    fn value(&self) -> Value {
        Members::new()
            .with("group", string(&self.group))
            .with("name", string(&self.name))
            .with(
                "options",
                Value::Array(self.options.iter().map(ConfigSelectOption::value).collect()),
            )
            .into()
    }
}

/// A session that `session/list` names.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SessionInfo {
    pub session_id: String,
    pub cwd: String,
}

impl SessionInfo {
    pub(crate) fn read(value: &Value, path: &str) -> Result<SessionInfo, Invalid> {
        let session = Object::new(value, path)?;
        Ok(SessionInfo {
            session_id: session.string("sessionId")?,
            cwd: session.string("cwd")?,
        })
    }

    pub(crate) fn value(&self) -> Value {
        Members::new()
            .with("sessionId", string(&self.session_id))
            .with("cwd", string(&self.cwd))
            .into()
    }
}

/// An agent in the store, as `_ap/agents` names it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AgentInfo {
    pub name: String,
    /// The harness that its `AGENT` names.
    pub harness: String,
}

impl AgentInfo {
    pub(crate) fn read(value: &Value, path: &str) -> Result<AgentInfo, Invalid> {
        let agent = Object::new(value, path)?;
        Ok(AgentInfo {
            name: agent.string("name")?,
            harness: agent.string("harness")?,
        })
    }

    pub(crate) fn value(&self) -> Value {
        Members::new()
            .with("name", string(&self.name))
            .with("harness", string(&self.harness))
            .into()
    }
}

/// An active run, as `_ap/runs` names it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RunInfo {
    pub run: String,
    pub agent: String,
    /// When it started, in RFC 3339 format.
    pub started: String,
    /// The run that called it, if one did. It is written as `null`.
    pub caller: Option<String>,
}

impl RunInfo {
    pub(crate) fn read(value: &Value, path: &str) -> Result<RunInfo, Invalid> {
        let run = Object::new(value, path)?;
        Ok(RunInfo {
            run: run.string("run")?,
            agent: run.string("agent")?,
            started: run.string("started")?,
            caller: run.optional_string("caller")?,
        })
    }

    pub(crate) fn value(&self) -> Value {
        Members::new()
            .with("run", string(&self.run))
            .with("agent", string(&self.agent))
            .with("started", string(&self.started))
            .with("caller", self.caller.as_deref().map_or(Value::Null, string))
            .into()
    }
}

/// A turn's token counts, kept under `ap/usage` in a turn answer's `_meta`.
///
/// A member that the harness didn't report in full is `None` (absent in JSON),
/// and is never `0` or a partial count. [`TurnUsage::total_tokens`] is
/// `input_tokens + output_tokens`, and absent when either is.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct TurnUsage {
    pub input_tokens: Option<u64>,
    pub cached_read_tokens: Option<u64>,
    pub cached_write_tokens: Option<u64>,
    pub output_tokens: Option<u64>,
    pub thought_tokens: Option<u64>,
}

impl TurnUsage {
    /// `input_tokens + output_tokens`, or `None` when either is absent (or
    /// when their sum overflows `u64`).
    pub fn total_tokens(&self) -> Option<u64> {
        self.input_tokens?.checked_add(self.output_tokens?)
    }

    /// Whether no token count is present.
    pub fn is_empty(&self) -> bool {
        self.input_tokens.is_none()
            && self.cached_read_tokens.is_none()
            && self.cached_write_tokens.is_none()
            && self.output_tokens.is_none()
            && self.thought_tokens.is_none()
    }

    /// Adds up each member over all requests in a turn. A member that any
    /// request didn't report (or whose sum overflows `u64`) is `None`, never
    /// `0` or a partial count. Returns `None` if `requests` is empty or no
    /// member was reported in full.
    pub fn sum(requests: &[TurnUsage]) -> Option<TurnUsage> {
        if requests.is_empty() {
            return None;
        }
        let add_all = |pick: fn(&TurnUsage) -> Option<u64>| -> Option<u64> {
            requests
                .iter()
                .try_fold(0u64, |acc, item| acc.checked_add(pick(item)?))
        };
        let summed = TurnUsage {
            input_tokens: add_all(|u| u.input_tokens),
            cached_read_tokens: add_all(|u| u.cached_read_tokens),
            cached_write_tokens: add_all(|u| u.cached_write_tokens),
            output_tokens: add_all(|u| u.output_tokens),
            thought_tokens: add_all(|u| u.thought_tokens),
        };
        (!summed.is_empty()).then_some(summed)
    }

    pub fn read(value: &Value, path: &str) -> Result<TurnUsage, Invalid> {
        let usage = Object::new(value, path)?;
        let parsed = TurnUsage {
            input_tokens: usage.optional_u64("inputTokens")?,
            cached_read_tokens: usage.optional_u64("cachedReadTokens")?,
            cached_write_tokens: usage.optional_u64("cachedWriteTokens")?,
            output_tokens: usage.optional_u64("outputTokens")?,
            thought_tokens: usage.optional_u64("thoughtTokens")?,
        };
        let total = usage.optional_u64("totalTokens")?;
        match (parsed.input_tokens, parsed.output_tokens, total) {
            (Some(input), Some(output), Some(got)) => {
                if input.checked_add(output) != Some(got) {
                    return Err(Invalid(format!(
                        "{} must equal inputTokens + outputTokens",
                        usage.path("totalTokens")
                    )));
                }
            }
            (Some(_), Some(_), None) => {
                return Err(Invalid(format!(
                    "{} is missing when inputTokens and outputTokens are both present",
                    usage.path("totalTokens")
                )));
            }
            (_, _, Some(_)) => {
                return Err(Invalid(format!(
                    "{} must be absent when inputTokens or outputTokens is absent",
                    usage.path("totalTokens")
                )));
            }
            (_, _, None) => {}
        }
        if parsed.is_empty() {
            return Err(Invalid(format!("{path} has no token counts")));
        }
        Ok(parsed)
    }

    pub fn value(&self) -> Result<Value, Invalid> {
        if self.is_empty() {
            return Err(Invalid("ap/usage has no token counts".to_string()));
        }
        let total = match (self.input_tokens, self.output_tokens) {
            (Some(input), Some(output)) => Some(
                input
                    .checked_add(output)
                    .ok_or_else(|| Invalid("ap/usage.totalTokens overflows u64".to_string()))?,
            ),
            _ => None,
        };
        Ok(Members::new()
            .maybe("inputTokens", self.input_tokens.map(unsigned))
            .maybe("cachedReadTokens", self.cached_read_tokens.map(unsigned))
            .maybe("cachedWriteTokens", self.cached_write_tokens.map(unsigned))
            .maybe("outputTokens", self.output_tokens.map(unsigned))
            .maybe("thoughtTokens", self.thought_tokens.map(unsigned))
            .maybe("totalTokens", total.map(unsigned))
            .into())
    }
}

/// Whether `text` is an RFC 3339 timestamp in UTC (`YYYY-MM-DDTHH:MM:SSZ` or
/// `YYYY-MM-DDTHH:MM:SS.<digits>Z`).
pub fn is_rfc3339_utc(text: &str) -> bool {
    let bytes = text.as_bytes();
    if bytes.len() < 20 || bytes[bytes.len() - 1] != b'Z' {
        return false;
    }
    if bytes[4] != b'-'
        || bytes[7] != b'-'
        || bytes[10] != b'T'
        || bytes[13] != b':'
        || bytes[16] != b':'
    {
        return false;
    }
    let digits = |slice: &[u8]| -> Option<u32> {
        if !slice.iter().all(u8::is_ascii_digit) {
            return None;
        }
        std::str::from_utf8(slice).ok()?.parse().ok()
    };
    let (Some(year), Some(month), Some(day), Some(hour), Some(minute), Some(second)) = (
        digits(&bytes[0..4]),
        digits(&bytes[5..7]),
        digits(&bytes[8..10]),
        digits(&bytes[11..13]),
        digits(&bytes[14..16]),
        digits(&bytes[17..19]),
    ) else {
        return false;
    };
    if !(1..=12).contains(&month) || hour > 23 || minute > 59 || second > 60 {
        return false;
    }
    let leap = (year.is_multiple_of(4) && !year.is_multiple_of(100)) || year.is_multiple_of(400);
    let max_day = match month {
        2 if leap => 29,
        2 => 28,
        4 | 6 | 9 | 11 => 30,
        _ => 31,
    };
    if !(1..=max_day).contains(&day) {
        return false;
    }
    let frac = &bytes[19..bytes.len() - 1];
    frac.is_empty()
        || (frac.len() >= 2 && frac[0] == b'.' && frac[1..].iter().all(u8::is_ascii_digit))
}

/// The three keys of `ap`'s own in a transcript message's `_meta`:
/// `ap/time`, `ap/usage`, and `ap/model`.
///
/// They live in the `_meta` of a message's `params`, or of its `result` for an
/// answer. `ap/time` holds when `ap` kept the message in RFC 3339 UTC format
/// and is never on an error response. `ap/usage` and `ap/model` are only on a
/// turn's successful answer (`session/prompt` response).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct TranscriptMeta {
    pub time: Option<String>,
    pub usage: Option<TurnUsage>,
    pub model: Option<String>,
}

impl TranscriptMeta {
    /// Metadata carrying only `ap/time`.
    pub fn at(time: impl Into<String>) -> Self {
        Self {
            time: Some(time.into()),
            usage: None,
            model: None,
        }
    }

    pub fn is_empty(&self) -> bool {
        self.time.is_none() && self.usage.is_none() && self.model.is_none()
    }

    pub(crate) fn read(
        parent: &Object,
        allow_turn_fields: bool,
    ) -> Result<TranscriptMeta, Invalid> {
        let Some(meta) = parent.optional_object("_meta")? else {
            return Ok(TranscriptMeta::default());
        };
        let time = meta.optional_string("ap/time")?;
        if let Some(time) = &time {
            validate_time(time, &meta.path("ap/time"))?;
        }
        let usage = if !allow_turn_fields {
            if meta.has("ap/usage") {
                return Err(turn_only_error(&meta.path("ap/usage")));
            }
            None
        } else {
            meta.get("ap/usage")
                .map(|value| TurnUsage::read(value, &meta.path("ap/usage")))
                .transpose()?
        };
        let model = if !allow_turn_fields {
            if meta.has("ap/model") {
                return Err(turn_only_error(&meta.path("ap/model")));
            }
            None
        } else {
            let model = meta.optional_string("ap/model")?;
            if let Some(model) = &model {
                validate_model(model, &meta.path("ap/model"))?;
            }
            model
        };
        Ok(TranscriptMeta { time, usage, model })
    }

    pub(crate) fn members(
        &self,
        parent_path: &str,
        allow_turn_fields: bool,
    ) -> Result<Members, Invalid> {
        let key_path = |key: &str| format!("{parent_path}._meta.{key}");
        if let Some(time) = &self.time {
            validate_time(time, &key_path("ap/time"))?;
        }
        let usage = match &self.usage {
            Some(_) if !allow_turn_fields => return Err(turn_only_error(&key_path("ap/usage"))),
            Some(usage) => Some(usage.value()?),
            None => None,
        };
        let model = match &self.model {
            Some(_) if !allow_turn_fields => return Err(turn_only_error(&key_path("ap/model"))),
            Some(model) => {
                validate_model(model, &key_path("ap/model"))?;
                Some(string(model))
            }
            None => None,
        };
        Ok(Members::new()
            .maybe("ap/time", self.time.as_deref().map(string))
            .maybe("ap/usage", usage)
            .maybe("ap/model", model))
    }
}

fn validate_time(time: &str, path: &str) -> Result<(), Invalid> {
    if !is_rfc3339_utc(time) {
        return Err(Invalid(format!("{path} is not an RFC 3339 UTC timestamp")));
    }
    Ok(())
}

fn validate_model(model: &str, path: &str) -> Result<(), Invalid> {
    if model.is_empty() {
        return Err(Invalid(format!("{path} is empty")));
    }
    Ok(())
}

fn turn_only_error(path: &str) -> Invalid {
    Invalid(format!("{path} is only on a turn's answer"))
}

/// Merges `extra` into the `_meta` object of `target`, creating `_meta` if
/// absent and replacing any matching keys so no member name is repeated.
pub(crate) fn merge_meta(target: &mut Value, extra: Members, path: &str) -> Result<(), Invalid> {
    if extra.is_empty() {
        return Ok(());
    }
    let Value::Object(members) = target else {
        return Err(Invalid(format!("{path} is not an object")));
    };
    let extra = extra.into_vec();
    match members.iter_mut().find(|(key, _)| key == "_meta") {
        Some((_, slot @ Value::Null)) => *slot = Value::Object(extra),
        Some((_, Value::Object(existing))) => {
            existing.retain(|(key, _)| !extra.iter().any(|(added, _)| added == key));
            existing.extend(extra);
        }
        Some(_) => return Err(Invalid(format!("{path}._meta is not an object"))),
        None => members.push(("_meta".to_string(), Value::Object(extra))),
    }
    Ok(())
}
