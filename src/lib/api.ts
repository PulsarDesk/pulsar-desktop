// Bridge between the SvelteKit UI and the Rust core (pulsar-core) exposed via
// Tauri commands. When running outside Tauri (e.g. `vite dev` in a browser, or
// component tests) it falls back to a deterministic mock so the UI is fully
// usable without the native shell.
//
// This file is a barrel: the implementation lives in cohesive sibling modules
// (`api.types`, `api.invoke`, `api.commands`, `api.events`, `api.dom`) and is
// re-exported here so every `import { … } from '#lib/api'` is unaffected.

export type {
	ScannedApp,
	FoundGame,
	GameInfo,
	LanDevice,
	PlayInfo,
	DataText,
	FileRecv,
	Transfer,
	TransferAct,
	TransferSide,
	FsEntry,
	FsEntries,
	SessionEvent,
	AuthPrompt,
	RemoteSources,
	DeviceCredInfo,
	PairOutcome,
	PairedDevice
} from './api.types';

export { isTauri } from './api.invoke';

export type { NavInput, GameArt, InputActivity } from './api.events';

export { api } from './api.commands';
export type { QsMode, QsDisplay, QsWifiNet, QsWifiList, QsPower, BtStatus, BtDevice } from './api.commands';

export {
	onLocalCaps,
	onGamepadNav,
	onChatMsg,
	onChatBubbles,
	onCallBtns,
	onHostChat,
	onOpenChat,
	onClipboardIn,
	onDataClip,
	onFileRecv,
	onToasts,
	onCallState,
	onTransfer,
	onFsEntries,
	onPeerAvatar,
	onPeerName,
	onPeerId,
	onPairedDevicesChanged,
	onConnectionsChanged,
	onHostPointerLock,
	onKbdLeave,
	onKbdEngaged,
	onKbdReleased,
	onKbdDetach,
	onOverlayToggle,
	onFullscreenToggle,
	onCliConnect,
	onOverlayCmd,
	onOverlayEnd,
	onOverlayClose,
	onSystemSleep,
	onSystemWake,
	onOverlayControl,
	onOverlayChat,
	onOverlayFs,
	onOverlayFiles,
	onWindowBlur,
	onWindowPin,
	onPipReturn,
	onPipRestore,
	onPipHover,
	onPipPress,
	onShortcut,
	onPlayEnded,
	onPlayReady,
	onPlayOptimizing,
	onReverseRequest,
	onConnPhase,
	onConnProbe,
	onPlayRtt,
	onMicLevel,
	onLibraryScan,
	type LibraryScanProgress,
	onPlayNotice,
	onPlayStats,
	onPlayVStats,
	onPlayDecoder,
	onPlayDims,
	onHostPointer,
	onHostDisplays,
	onHostDisplayStreamed,
	onSessionEvent,
	onAuthPrompt,
	onNodePort,
	onGuideToggle,
	onPadWake,
	onTabAdopt,
	onTabDropHover,
	onPlayError,
	onTabMergeInto,
	onInputWindow,
	onInputActivity,
	onPadJoined,
	onGameArt,
	onGameHostIdentity,
	onControllerConnected,
	onNodeId,
	onNodeVersionError,
	onHostScreenPermission,
	onSharedHost,
	onSessionPassword,
	onRelayE2e
} from './api.events';

export {
	copyText,
	setFullscreen,
	readClipboard,
	windowControl,
	isWindowMaximized,
	startWindowResize,
	onFileDrop
} from './api.dom';
export type { ResizeEdge } from './api.dom';
