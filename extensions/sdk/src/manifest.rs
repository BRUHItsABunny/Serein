use serde::{Deserialize, Serialize};

/// Package metadata without UI placement fields. Existing manifest and action literals work unchanged.
pub type Manifest = ManifestWithActions<Action>;

/// Package metadata whose actions may request native UI placement.
pub type PlacementManifest = ManifestWithActions<PlacedAction>;

/// Package metadata for authoring tools and tests, not an invocation or a permission grant.
/// Serde checks the document shape; the host remains responsible for semantic validation.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields, bound(deserialize = "A: Deserialize<'de>"))]
pub struct ManifestWithActions<A> {
	pub api_version: u32,
	pub id: String,
	pub name: String,
	pub version: String,
	pub author: String,
	pub license: String,
	pub source: String,
	pub kind: ExtensionKind,
	#[serde(default)]
	pub capabilities: Vec<Capability>,
	#[serde(default)]
	pub actions: Vec<A>,
	/// HTTPS origins [`crate::host::https`] may reach, such as `https://api.example.org`;
	/// requires the `network` capability.
	#[serde(default, skip_serializing_if = "Vec::is_empty")]
	pub network: Vec<String>,
	/// Values the user enters, such as API keys. Reference one as `{{secret.<id>}}` in a
	/// [`crate::host::https`] request; the host fills it in for its origins only and the
	/// plugin never reads it.
	#[serde(default, skip_serializing_if = "Vec::is_empty")]
	pub secrets: Vec<SecretSpec>,
	/// Topics [`crate::host::topics::broadcast`] may send, such as `serein.captions/1`.
	#[serde(default, skip_serializing_if = "Vec::is_empty")]
	pub broadcasts: Vec<String>,
	/// Topics this plugin receives in its [`Surface::Topic`] action.
	#[serde(default, skip_serializing_if = "Vec::is_empty")]
	pub subscribes: Vec<String>,
}

/// A secret the user enters for the plugin.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SecretSpec {
	/// Lowercase letters, digits and `_`, at most 32.
	pub id: String,
	/// Shown where the user enters the value.
	pub label: String,
	/// Origins from `network` that may receive it.
	pub origins: Vec<String>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ExtensionKind {
	Plugin,
	Theme,
}

/// Explicit permissions requested by a manifest. Each still requires user consent.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Capability {
	RichPresence,
	RelationshipControl,
	AccountControl,
	AudioSettings,
	VoiceConnect,
	CameraControl,

	MessageSend,
	MessageManage,
	ReactionsControl,
	ReadStateControl,
	ThreadsControl,
	ChannelControl,
	ServerControl,
	RoleControl,
	ModerationControl,
	MediaControl,
	ActionFeedback,
	DataQueries,
	MessagingSettings,
	GuildFolders,

	MessageContent,
	ForumData,
	ConversationActivity,
	ChannelMetadata,
	MemberDetails,
	SelectedMessage,
	Composer,
	Storage,
	DeletedMessages,
	ImageSharing,
	Appearance,
	MessageEvents,
	AppContext,
	ChannelDirectory,
	Timeline,
	Members,
	Presence,
	VoiceState,
	ReadState,
	LocalSettings,
	NotificationSettings,
	Navigation,
	LocalNotices,
	ClipboardWrite,
	VoiceControl,
	AppEvents,
	AccountProfile,
	GuildDirectory,
	ChannelDetails,
	DataEvents,
	MessageDetails,
	Relationships,
	ExternalNavigation,
	ContextMenus,
	InterfaceTweaks,
	InterfaceUi,
	StartScreen,
	/// Import [`crate::host::now_ms`].
	Clock,
	/// Import [`crate::host::fill_random`].
	Random,
	/// Use [`crate::host::db`], a private SQLite database.
	Database,
	/// Use [`crate::host::journal`] in a [`Surface::Journal`] action.
	MessageJournal,
	/// Use [`crate::host::https`] for the manifest's `network` origins.
	Network,
	/// Rewrite drafts in a [`Surface::Send`] action; see [`crate::SendInvocation`].
	SendHook,
	/// Return [`crate::Annotation`]s from [`Surface::Annotate`] and [`Surface::Message`] actions.
	MessageAnnotations,
	/// Reword or hide desktop alerts in a [`Surface::Notification`] action; see
	/// [`crate::NotificationInvocation`].
	Notifications,
	/// Show a [`crate::Page`] in the main area from activation and panel actions; see
	/// [`crate::PageOutput`].
	Pages,
	/// Show caption lines above the call controls; see [`crate::CaptionOutput`].
	CallCaptions,
	/// Use [`crate::host::files`]: a private folder and folders or files the user picks.
	Files,
	/// Stay loaded during calls and receive [`crate::MediaBatch`]es in a
	/// [`Surface::Media`] action.
	MediaWorker,
	/// Receive decrypted call packets in media batches and ask for keyframes. Requires
	/// `media_worker`.
	MediaPackets,
	/// Receive 16 kHz mono samples per speaker in media batches. Requires `media_worker`.
	MediaAudio,
	/// Save original attachments into the private folder with [`crate::host::archive`].
	/// Requires `files`.
	MediaArchive,
	/// Also receive the user's own microphone, camera and screen share, as sent, in media
	/// batches. Requires `media_packets`.
	MediaOwn,
	/// Use [`crate::host::speech`], the host's offline speech recognizer. Requires
	/// `media_worker`.
	SpeechRecognition,
	/// Add a dismissible, client-only preview to the selected conversation.
	LocalMessages,
	/// Apply allowed notification and mute changes for your own account from message- and
	/// app-event handlers, without an Apply button.
	BackgroundEffects,
	/// Display a labeled, reversible alternative to the loaded message's original text.
	MessageAlternatives,
	/// Show short status text beside the composer in response to draft changes.
	ComposerStatus,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Surface {
	Message,
	Composer,
	Panel,
	Activation,
	MessageEvent,
	AppEvent,
	Tick,
	User,
	Channel,
	Server,
	Role,
	/// Host-scheduled message journal delivery; read entries with [`crate::host::journal::read`].
	Journal,
	/// Host-scheduled delivery of approved broadcasts; read them with [`crate::host::topics::read`].
	Topic,
	/// The user is sending a message in a channel where they switched this hook on; decode
	/// [`crate::SendInvocation`] and return the rewritten draft in `replacement`.
	Send,
	/// Host-scheduled batches of messages to annotate; decode [`crate::AnnotateInvocation`]
	/// and return [`crate::AnnotationOutput`].
	Annotate,
	/// Runs before each desktop alert; decode [`crate::NotificationInvocation`] and return
	/// [`crate::NotificationOutput`].
	Notification,
	/// Runs once per batch in an instance kept loaded during a call; decode
	/// [`crate::MediaInvocation`]. It may return only captions.
	Media,
	/// An entry in the call controls' More menu; decode [`crate::MenuInvocation`], whose
	/// target is [`crate::MenuTarget::Call`]. Requires `context_menus`.
	Call,
	/// Read the draft after typing pauses and return status text.
	Draft,
}

/// Where an action sits, unless the user keeps its plugin grouped under its name.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Placement {
	/// Menus: first entries.
	Top,
	/// Message menu: right after the copy entries (the default for message actions).
	#[default]
	AfterCopy,
	/// Menus: last entries.
	Bottom,
	/// Message actions: a toolbar button while hovering a message. Needs an icon.
	Toolbar,
	/// Composer actions: a composer bar button. Needs an icon.
	Bar,
	/// Composer actions: an entry in the composer's "Tools" menu.
	Tools,
}

/// Declared entry point; its ID arrives in `Invocation::action`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Action {
	pub id: String,
	pub label: String,
	pub surface: Surface,
}

/// Declared entry point with optional native UI placement metadata.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PlacedAction {
	pub id: String,
	pub label: String,
	pub surface: Surface,
	/// The plugin's own SVG glyph, at most 8 KiB; only its shape is drawn.
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub icon: Option<String>,
	/// Where the action sits, unless the user keeps its plugin grouped under its name.
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub placement: Option<Placement>,
	/// The plugin's own submenu for this action, e.g. "Privacy Pruning".
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub menu: Option<String>,
	/// A composer button that stays on or off; its state arrives as the `on` value.
	#[serde(default, skip_serializing_if = "std::ops::Not::not")]
	pub toggle: bool,
	/// A toggle's icon while it is on.
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub icon_on: Option<String>,
	/// A composer bar button shown only while the draft has text.
	#[serde(default, skip_serializing_if = "std::ops::Not::not")]
	pub needs_draft: bool,
}
