//! Port of `MediaBrowser.Model.Session`.
//!
//! Playback control commands, the WebSocket message taxonomy, the
//! `TranscodeReason` flags, and the session request/state DTOs. On the wire a
//! set of transcode reasons is a JSON array of PascalCase strings, so
//! [`TranscodeReason`] is the serde/schema type; [`TranscodeReasons`] is the
//! internal `bitflags` bitmask the `StreamBuilder` accumulates.

use bitflags::bitflags;
use serde::{Deserialize, Serialize};
use utoipa::ToSchema;

mod authentication_result;
mod client_capabilities;
mod general_command;
mod message_command;
mod playback_info;
mod player_state_info;
mod requests;
mod transcoding_info;

pub use authentication_result::AuthenticationResult;
pub use client_capabilities::ClientCapabilities;
pub use general_command::GeneralCommand;
pub use message_command::MessageCommand;
pub use playback_info::{
    PlaybackProgressInfo, PlaybackStartInfo, PlaybackStopInfo, QueueItem, SessionUserInfo,
    UserDataChangeInfo,
};
pub use player_state_info::PlayerStateInfo;
pub use requests::{BrowseRequest, PlayRequest, PlaystateRequest};
pub use transcoding_info::TranscodingInfo;

/// The play method.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, ToSchema)]
#[serde(rename_all = "PascalCase")]
#[repr(i32)]
pub enum PlayMethod {
    /// The media is transcoded before it is sent to the client.
    #[default]
    Transcode = 0,
    /// The media is remuxed into a compatible container without re-encoding.
    DirectStream = 1,
    /// The media is sent to the client as-is.
    DirectPlay = 2,
    /// An unnamed C# enum value, retained on read and written as a number.
    #[serde(untagged)]
    Unrecognized(i32),
}

crate::json::enums::wire_enum! {
    PlayMethod, None, {
        Transcode => ("Transcode", 0),
        DirectStream => ("DirectStream", 1),
        DirectPlay => ("DirectPlay", 2),
    }
}

/// Enum `PlayCommand`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "PascalCase")]
pub enum PlayCommand {
    /// The play now.
    #[default]
    PlayNow = 0,
    /// The play next.
    PlayNext = 1,
    /// The play last.
    PlayLast = 2,
    /// The play instant mix.
    PlayInstantMix = 3,
    /// The play shuffle.
    PlayShuffle = 4,
}

/// Enum `PlaybackOrder`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, ToSchema)]
#[serde(rename_all = "PascalCase")]
#[repr(i32)]
pub enum PlaybackOrder {
    /// Sorted playlist.
    #[default]
    Default = 0,
    /// Shuffled playlist.
    Shuffle = 1,
    /// An unnamed C# enum value, retained on read and written as a number.
    #[serde(untagged)]
    Unrecognized(i32),
}

crate::json::enums::wire_enum! {
    PlaybackOrder, None, {
        Default => ("Default", 0),
        Shuffle => ("Shuffle", 1),
    }
}

/// The repeat mode of a play queue.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, ToSchema)]
#[serde(rename_all = "PascalCase")]
#[repr(i32)]
pub enum RepeatMode {
    /// Nothing is repeated.
    #[default]
    RepeatNone = 0,
    /// The whole queue is repeated.
    RepeatAll = 1,
    /// The current item is repeated.
    RepeatOne = 2,
    /// An unnamed C# enum value, retained on read and written as a number.
    #[serde(untagged)]
    Unrecognized(i32),
}

crate::json::enums::wire_enum! {
    RepeatMode, None, {
        RepeatNone => ("RepeatNone", 0),
        RepeatAll => ("RepeatAll", 1),
        RepeatOne => ("RepeatOne", 2),
    }
}

/// Enum `PlaystateCommand`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "PascalCase")]
pub enum PlaystateCommand {
    /// The stop.
    #[default]
    Stop,
    /// The pause.
    Pause,
    /// The unpause.
    Unpause,
    /// The next track.
    NextTrack,
    /// The previous track.
    PreviousTrack,
    /// The seek.
    Seek,
    /// The rewind.
    Rewind,
    /// The fast forward.
    FastForward,
    /// The play/pause toggle.
    PlayPause,
}

/// A set of known remote-control commands a client can issue.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, ToSchema)]
#[serde(rename_all = "PascalCase")]
#[repr(i32)]
pub enum GeneralCommandType {
    /// Move the focus up. The C# default (0).
    #[default]
    MoveUp = 0,
    /// Move the focus down.
    MoveDown = 1,
    /// Move the focus left.
    MoveLeft = 2,
    /// Move the focus right.
    MoveRight = 3,
    /// Page up.
    PageUp = 4,
    /// Page down.
    PageDown = 5,
    /// Jump to the previous letter.
    PreviousLetter = 6,
    /// Jump to the next letter.
    NextLetter = 7,
    /// Toggle the on-screen display.
    ToggleOsd = 8,
    /// Toggle the context menu.
    ToggleContextMenu = 9,
    /// Select the focused item.
    Select = 10,
    /// Go back.
    Back = 11,
    /// Take a screenshot.
    TakeScreenshot = 12,
    /// Send a key.
    SendKey = 13,
    /// Send a string.
    SendString = 14,
    /// Go to the home screen.
    GoHome = 15,
    /// Go to settings.
    GoToSettings = 16,
    /// Increase the volume.
    VolumeUp = 17,
    /// Decrease the volume.
    VolumeDown = 18,
    /// Mute.
    Mute = 19,
    /// Unmute.
    Unmute = 20,
    /// Toggle mute.
    ToggleMute = 21,
    /// Set the volume to a specific level.
    SetVolume = 22,
    /// Set the audio stream index.
    SetAudioStreamIndex = 23,
    /// Set the subtitle stream index.
    SetSubtitleStreamIndex = 24,
    /// Toggle fullscreen.
    ToggleFullscreen = 25,
    /// Display content.
    DisplayContent = 26,
    /// Go to search.
    GoToSearch = 27,
    /// Display a message.
    DisplayMessage = 28,
    /// Set the repeat mode.
    SetRepeatMode = 29,
    /// Channel up.
    ChannelUp = 30,
    /// Channel down.
    ChannelDown = 31,
    /// Show the guide.
    Guide = 32,
    /// Toggle stats.
    ToggleStats = 33,
    /// Play a specific media source.
    PlayMediaSource = 34,
    /// Play trailers.
    PlayTrailers = 35,
    /// Set the shuffle-queue mode.
    SetShuffleQueue = 36,
    /// Report play state.
    PlayState = 37,
    /// Play the next item.
    PlayNext = 38,
    /// Toggle the on-screen-display menu.
    ToggleOsdMenu = 39,
    /// Play.
    Play = 40,
    /// Set the maximum streaming bitrate.
    SetMaxStreamingBitrate = 41,
    /// Set the playback order.
    SetPlaybackOrder = 42,
    /// An unnamed C# enum value, retained on read and written as a number.
    #[serde(untagged)]
    Unrecognized(i32),
}

crate::json::enums::wire_enum! {
    GeneralCommandType, None, {
        MoveUp => ("MoveUp", 0),
        MoveDown => ("MoveDown", 1),
        MoveLeft => ("MoveLeft", 2),
        MoveRight => ("MoveRight", 3),
        PageUp => ("PageUp", 4),
        PageDown => ("PageDown", 5),
        PreviousLetter => ("PreviousLetter", 6),
        NextLetter => ("NextLetter", 7),
        ToggleOsd => ("ToggleOsd", 8),
        ToggleContextMenu => ("ToggleContextMenu", 9),
        Select => ("Select", 10),
        Back => ("Back", 11),
        TakeScreenshot => ("TakeScreenshot", 12),
        SendKey => ("SendKey", 13),
        SendString => ("SendString", 14),
        GoHome => ("GoHome", 15),
        GoToSettings => ("GoToSettings", 16),
        VolumeUp => ("VolumeUp", 17),
        VolumeDown => ("VolumeDown", 18),
        Mute => ("Mute", 19),
        Unmute => ("Unmute", 20),
        ToggleMute => ("ToggleMute", 21),
        SetVolume => ("SetVolume", 22),
        SetAudioStreamIndex => ("SetAudioStreamIndex", 23),
        SetSubtitleStreamIndex => ("SetSubtitleStreamIndex", 24),
        ToggleFullscreen => ("ToggleFullscreen", 25),
        DisplayContent => ("DisplayContent", 26),
        GoToSearch => ("GoToSearch", 27),
        DisplayMessage => ("DisplayMessage", 28),
        SetRepeatMode => ("SetRepeatMode", 29),
        ChannelUp => ("ChannelUp", 30),
        ChannelDown => ("ChannelDown", 31),
        Guide => ("Guide", 32),
        ToggleStats => ("ToggleStats", 33),
        PlayMediaSource => ("PlayMediaSource", 34),
        PlayTrailers => ("PlayTrailers", 35),
        SetShuffleQueue => ("SetShuffleQueue", 36),
        PlayState => ("PlayState", 37),
        PlayNext => ("PlayNext", 38),
        ToggleOsdMenu => ("ToggleOsdMenu", 39),
        Play => ("Play", 40),
        SetMaxStreamingBitrate => ("SetMaxStreamingBitrate", 41),
        SetPlaybackOrder => ("SetPlaybackOrder", 42),
    }
}

/// The different kinds of messages used in the WebSocket API.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, ToSchema)]
#[serde(rename_all = "PascalCase")]
#[repr(i32)]
pub enum SessionMessageType {
    /// Server → client: force a keep-alive.
    ForceKeepAlive,
    /// Server → client: a general command.
    GeneralCommand,
    /// Server → client: user data changed.
    UserDataChanged,
    /// Server → client: sessions update.
    Sessions,
    /// Server → client: play.
    Play,
    /// Server → client: sync-play command.
    SyncPlayCommand,
    /// Server → client: sync-play group update.
    SyncPlayGroupUpdate,
    /// Server → client: play state.
    Playstate,
    /// Server → client: restart required.
    RestartRequired,
    /// Server → client: server shutting down.
    ServerShuttingDown,
    /// Server → client: server restarting.
    ServerRestarting,
    /// Server → client: library changed.
    LibraryChanged,
    /// Server → client: user deleted.
    UserDeleted,
    /// Server → client: user updated.
    UserUpdated,
    /// Server → client: series timer created.
    SeriesTimerCreated,
    /// Server → client: timer created.
    TimerCreated,
    /// Server → client: series timer cancelled.
    SeriesTimerCancelled,
    /// Server → client: timer cancelled.
    TimerCancelled,
    /// Server → client: refresh progress.
    RefreshProgress,
    /// Server → client: scheduled task ended.
    ScheduledTaskEnded,
    /// Server → client: package installation cancelled.
    PackageInstallationCancelled,
    /// Server → client: package installation failed.
    PackageInstallationFailed,
    /// Server → client: package installation completed.
    PackageInstallationCompleted,
    /// Server → client: package installing.
    PackageInstalling,
    /// Server → client: package uninstalled.
    PackageUninstalled,
    /// Server → client: activity log entry.
    ActivityLogEntry,
    /// Server → client: scheduled tasks info.
    ScheduledTasksInfo,
    /// Client → server: start activity-log entries.
    ActivityLogEntryStart,
    /// Client → server: stop activity-log entries.
    ActivityLogEntryStop,
    /// Client → server: start sessions.
    SessionsStart,
    /// Client → server: stop sessions.
    SessionsStop,
    /// Client → server: start scheduled-tasks info.
    ScheduledTasksInfoStart,
    /// Client → server: stop scheduled-tasks info.
    ScheduledTasksInfoStop,
    /// Shared: keep-alive.
    KeepAlive,
    /// An unnamed C# enum value, retained on read and written as a number.
    #[serde(untagged)]
    Unrecognized(i32),
}

crate::json::enums::wire_enum! {
    SessionMessageType, None, {
        ForceKeepAlive => ("ForceKeepAlive", 0),
        GeneralCommand => ("GeneralCommand", 1),
        UserDataChanged => ("UserDataChanged", 2),
        Sessions => ("Sessions", 3),
        Play => ("Play", 4),
        SyncPlayCommand => ("SyncPlayCommand", 5),
        SyncPlayGroupUpdate => ("SyncPlayGroupUpdate", 6),
        Playstate => ("Playstate", 7),
        RestartRequired => ("RestartRequired", 8),
        ServerShuttingDown => ("ServerShuttingDown", 9),
        ServerRestarting => ("ServerRestarting", 10),
        LibraryChanged => ("LibraryChanged", 11),
        UserDeleted => ("UserDeleted", 12),
        UserUpdated => ("UserUpdated", 13),
        SeriesTimerCreated => ("SeriesTimerCreated", 14),
        TimerCreated => ("TimerCreated", 15),
        SeriesTimerCancelled => ("SeriesTimerCancelled", 16),
        TimerCancelled => ("TimerCancelled", 17),
        RefreshProgress => ("RefreshProgress", 18),
        ScheduledTaskEnded => ("ScheduledTaskEnded", 19),
        PackageInstallationCancelled => ("PackageInstallationCancelled", 20),
        PackageInstallationFailed => ("PackageInstallationFailed", 21),
        PackageInstallationCompleted => ("PackageInstallationCompleted", 22),
        PackageInstalling => ("PackageInstalling", 23),
        PackageUninstalled => ("PackageUninstalled", 24),
        ActivityLogEntry => ("ActivityLogEntry", 25),
        ScheduledTasksInfo => ("ScheduledTasksInfo", 26),
        ActivityLogEntryStart => ("ActivityLogEntryStart", 27),
        ActivityLogEntryStop => ("ActivityLogEntryStop", 28),
        SessionsStart => ("SessionsStart", 29),
        SessionsStop => ("SessionsStop", 30),
        ScheduledTasksInfoStart => ("ScheduledTasksInfoStart", 31),
        ScheduledTasksInfoStop => ("ScheduledTasksInfoStop", 32),
        KeepAlive => ("KeepAlive", 33),
    }
}

/// A single reason the server chose to transcode rather than direct-play.
///
/// This is the wire representation: a set of reasons serializes as a JSON
/// array of these PascalCase strings. For the internal accumulating bitmask
/// used by the stream builder see [`TranscodeReasons`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "PascalCase")]
pub enum TranscodeReason {
    /// The container is not supported.
    ContainerNotSupported,
    /// The video codec is not supported.
    VideoCodecNotSupported,
    /// The audio codec is not supported.
    AudioCodecNotSupported,
    /// The subtitle codec is not supported.
    SubtitleCodecNotSupported,
    /// The audio is external.
    AudioIsExternal,
    /// Secondary audio is not supported.
    SecondaryAudioNotSupported,
    /// The video profile is not supported.
    VideoProfileNotSupported,
    /// The video level is not supported.
    VideoLevelNotSupported,
    /// The video resolution is not supported.
    VideoResolutionNotSupported,
    /// The video bit depth is not supported.
    VideoBitDepthNotSupported,
    /// The video framerate is not supported.
    VideoFramerateNotSupported,
    /// The reference frame count is not supported.
    RefFramesNotSupported,
    /// Anamorphic video is not supported.
    AnamorphicVideoNotSupported,
    /// Interlaced video is not supported.
    InterlacedVideoNotSupported,
    /// The audio channel count is not supported.
    AudioChannelsNotSupported,
    /// The audio profile is not supported.
    AudioProfileNotSupported,
    /// The audio sample rate is not supported.
    AudioSampleRateNotSupported,
    /// The audio bit depth is not supported.
    AudioBitDepthNotSupported,
    /// The container bitrate exceeds the limit.
    ContainerBitrateExceedsLimit,
    /// The video bitrate is not supported.
    VideoBitrateNotSupported,
    /// The audio bitrate is not supported.
    AudioBitrateNotSupported,
    /// The video stream info is unknown.
    UnknownVideoStreamInfo,
    /// The audio stream info is unknown.
    UnknownAudioStreamInfo,
    /// A direct-play error occurred.
    DirectPlayError,
    /// The video range type is not supported.
    VideoRangeTypeNotSupported,
    /// The video codec tag is not supported.
    VideoCodecTagNotSupported,
    /// The stream count exceeds the limit.
    StreamCountExceedsLimit,
    /// The video rotation is not supported.
    VideoRotationNotSupported,
}

bitflags! {
    /// Bitmask of [`TranscodeReason`]s, mirroring the C# `[Flags] enum`.
    ///
    /// Bit positions are taken verbatim from `MediaBrowser.Model.Session.
    /// TranscodeReason` so accumulated masks match the upstream stream-builder
    /// logic exactly.
    #[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash)]
    pub struct TranscodeReasons: u32 {
        /// The container is not supported.
        const CONTAINER_NOT_SUPPORTED = 1 << 0;
        /// The video codec is not supported.
        const VIDEO_CODEC_NOT_SUPPORTED = 1 << 1;
        /// The audio codec is not supported.
        const AUDIO_CODEC_NOT_SUPPORTED = 1 << 2;
        /// The subtitle codec is not supported.
        const SUBTITLE_CODEC_NOT_SUPPORTED = 1 << 3;
        /// The audio is external.
        const AUDIO_IS_EXTERNAL = 1 << 4;
        /// Secondary audio is not supported.
        const SECONDARY_AUDIO_NOT_SUPPORTED = 1 << 5;
        /// The stream count exceeds the limit.
        const STREAM_COUNT_EXCEEDS_LIMIT = 1 << 26;
        /// The video profile is not supported.
        const VIDEO_PROFILE_NOT_SUPPORTED = 1 << 6;
        /// The video range type is not supported.
        const VIDEO_RANGE_TYPE_NOT_SUPPORTED = 1 << 24;
        /// The video codec tag is not supported.
        const VIDEO_CODEC_TAG_NOT_SUPPORTED = 1 << 25;
        /// The video level is not supported.
        const VIDEO_LEVEL_NOT_SUPPORTED = 1 << 7;
        /// The video resolution is not supported.
        const VIDEO_RESOLUTION_NOT_SUPPORTED = 1 << 8;
        /// The video bit depth is not supported.
        const VIDEO_BIT_DEPTH_NOT_SUPPORTED = 1 << 9;
        /// The video framerate is not supported.
        const VIDEO_FRAMERATE_NOT_SUPPORTED = 1 << 10;
        /// The video rotation is not supported.
        const VIDEO_ROTATION_NOT_SUPPORTED = 1 << 27;
        /// The reference frame count is not supported.
        const REF_FRAMES_NOT_SUPPORTED = 1 << 11;
        /// Anamorphic video is not supported.
        const ANAMORPHIC_VIDEO_NOT_SUPPORTED = 1 << 12;
        /// Interlaced video is not supported.
        const INTERLACED_VIDEO_NOT_SUPPORTED = 1 << 13;
        /// The audio channel count is not supported.
        const AUDIO_CHANNELS_NOT_SUPPORTED = 1 << 14;
        /// The audio profile is not supported.
        const AUDIO_PROFILE_NOT_SUPPORTED = 1 << 15;
        /// The audio sample rate is not supported.
        const AUDIO_SAMPLE_RATE_NOT_SUPPORTED = 1 << 16;
        /// The audio bit depth is not supported.
        const AUDIO_BIT_DEPTH_NOT_SUPPORTED = 1 << 17;
        /// The container bitrate exceeds the limit.
        const CONTAINER_BITRATE_EXCEEDS_LIMIT = 1 << 18;
        /// The video bitrate is not supported.
        const VIDEO_BITRATE_NOT_SUPPORTED = 1 << 19;
        /// The audio bitrate is not supported.
        const AUDIO_BITRATE_NOT_SUPPORTED = 1 << 20;
        /// The video stream info is unknown.
        const UNKNOWN_VIDEO_STREAM_INFO = 1 << 21;
        /// The audio stream info is unknown.
        const UNKNOWN_AUDIO_STREAM_INFO = 1 << 22;
        /// A direct-play error occurred.
        const DIRECT_PLAY_ERROR = 1 << 23;
    }
}

impl From<TranscodeReason> for TranscodeReasons {
    /// Lifts a single [`TranscodeReason`] into its one-bit mask.
    fn from(reason: TranscodeReason) -> Self {
        match reason {
            TranscodeReason::ContainerNotSupported => Self::CONTAINER_NOT_SUPPORTED,
            TranscodeReason::VideoCodecNotSupported => Self::VIDEO_CODEC_NOT_SUPPORTED,
            TranscodeReason::AudioCodecNotSupported => Self::AUDIO_CODEC_NOT_SUPPORTED,
            TranscodeReason::SubtitleCodecNotSupported => Self::SUBTITLE_CODEC_NOT_SUPPORTED,
            TranscodeReason::AudioIsExternal => Self::AUDIO_IS_EXTERNAL,
            TranscodeReason::SecondaryAudioNotSupported => Self::SECONDARY_AUDIO_NOT_SUPPORTED,
            TranscodeReason::VideoProfileNotSupported => Self::VIDEO_PROFILE_NOT_SUPPORTED,
            TranscodeReason::VideoLevelNotSupported => Self::VIDEO_LEVEL_NOT_SUPPORTED,
            TranscodeReason::VideoResolutionNotSupported => Self::VIDEO_RESOLUTION_NOT_SUPPORTED,
            TranscodeReason::VideoBitDepthNotSupported => Self::VIDEO_BIT_DEPTH_NOT_SUPPORTED,
            TranscodeReason::VideoFramerateNotSupported => Self::VIDEO_FRAMERATE_NOT_SUPPORTED,
            TranscodeReason::RefFramesNotSupported => Self::REF_FRAMES_NOT_SUPPORTED,
            TranscodeReason::AnamorphicVideoNotSupported => Self::ANAMORPHIC_VIDEO_NOT_SUPPORTED,
            TranscodeReason::InterlacedVideoNotSupported => Self::INTERLACED_VIDEO_NOT_SUPPORTED,
            TranscodeReason::AudioChannelsNotSupported => Self::AUDIO_CHANNELS_NOT_SUPPORTED,
            TranscodeReason::AudioProfileNotSupported => Self::AUDIO_PROFILE_NOT_SUPPORTED,
            TranscodeReason::AudioSampleRateNotSupported => Self::AUDIO_SAMPLE_RATE_NOT_SUPPORTED,
            TranscodeReason::AudioBitDepthNotSupported => Self::AUDIO_BIT_DEPTH_NOT_SUPPORTED,
            TranscodeReason::ContainerBitrateExceedsLimit => Self::CONTAINER_BITRATE_EXCEEDS_LIMIT,
            TranscodeReason::VideoBitrateNotSupported => Self::VIDEO_BITRATE_NOT_SUPPORTED,
            TranscodeReason::AudioBitrateNotSupported => Self::AUDIO_BITRATE_NOT_SUPPORTED,
            TranscodeReason::UnknownVideoStreamInfo => Self::UNKNOWN_VIDEO_STREAM_INFO,
            TranscodeReason::UnknownAudioStreamInfo => Self::UNKNOWN_AUDIO_STREAM_INFO,
            TranscodeReason::DirectPlayError => Self::DIRECT_PLAY_ERROR,
            TranscodeReason::VideoRangeTypeNotSupported => Self::VIDEO_RANGE_TYPE_NOT_SUPPORTED,
            TranscodeReason::VideoCodecTagNotSupported => Self::VIDEO_CODEC_TAG_NOT_SUPPORTED,
            TranscodeReason::StreamCountExceedsLimit => Self::STREAM_COUNT_EXCEEDS_LIMIT,
            TranscodeReason::VideoRotationNotSupported => Self::VIDEO_ROTATION_NOT_SUPPORTED,
        }
    }
}

/// Transcode-reason flags paired with their PascalCase names, ordered by
/// ascending numeric bit value (matching C# `Enum.GetValues`).
const TRANSCODE_REASON_ORDERED_NAMES: &[(TranscodeReasons, &str)] = &[
    (
        TranscodeReasons::CONTAINER_NOT_SUPPORTED,
        "ContainerNotSupported",
    ),
    (
        TranscodeReasons::VIDEO_CODEC_NOT_SUPPORTED,
        "VideoCodecNotSupported",
    ),
    (
        TranscodeReasons::AUDIO_CODEC_NOT_SUPPORTED,
        "AudioCodecNotSupported",
    ),
    (
        TranscodeReasons::SUBTITLE_CODEC_NOT_SUPPORTED,
        "SubtitleCodecNotSupported",
    ),
    (TranscodeReasons::AUDIO_IS_EXTERNAL, "AudioIsExternal"),
    (
        TranscodeReasons::SECONDARY_AUDIO_NOT_SUPPORTED,
        "SecondaryAudioNotSupported",
    ),
    (
        TranscodeReasons::VIDEO_PROFILE_NOT_SUPPORTED,
        "VideoProfileNotSupported",
    ),
    (
        TranscodeReasons::VIDEO_LEVEL_NOT_SUPPORTED,
        "VideoLevelNotSupported",
    ),
    (
        TranscodeReasons::VIDEO_RESOLUTION_NOT_SUPPORTED,
        "VideoResolutionNotSupported",
    ),
    (
        TranscodeReasons::VIDEO_BIT_DEPTH_NOT_SUPPORTED,
        "VideoBitDepthNotSupported",
    ),
    (
        TranscodeReasons::VIDEO_FRAMERATE_NOT_SUPPORTED,
        "VideoFramerateNotSupported",
    ),
    (
        TranscodeReasons::REF_FRAMES_NOT_SUPPORTED,
        "RefFramesNotSupported",
    ),
    (
        TranscodeReasons::ANAMORPHIC_VIDEO_NOT_SUPPORTED,
        "AnamorphicVideoNotSupported",
    ),
    (
        TranscodeReasons::INTERLACED_VIDEO_NOT_SUPPORTED,
        "InterlacedVideoNotSupported",
    ),
    (
        TranscodeReasons::AUDIO_CHANNELS_NOT_SUPPORTED,
        "AudioChannelsNotSupported",
    ),
    (
        TranscodeReasons::AUDIO_PROFILE_NOT_SUPPORTED,
        "AudioProfileNotSupported",
    ),
    (
        TranscodeReasons::AUDIO_SAMPLE_RATE_NOT_SUPPORTED,
        "AudioSampleRateNotSupported",
    ),
    (
        TranscodeReasons::AUDIO_BIT_DEPTH_NOT_SUPPORTED,
        "AudioBitDepthNotSupported",
    ),
    (
        TranscodeReasons::CONTAINER_BITRATE_EXCEEDS_LIMIT,
        "ContainerBitrateExceedsLimit",
    ),
    (
        TranscodeReasons::VIDEO_BITRATE_NOT_SUPPORTED,
        "VideoBitrateNotSupported",
    ),
    (
        TranscodeReasons::AUDIO_BITRATE_NOT_SUPPORTED,
        "AudioBitrateNotSupported",
    ),
    (
        TranscodeReasons::UNKNOWN_VIDEO_STREAM_INFO,
        "UnknownVideoStreamInfo",
    ),
    (
        TranscodeReasons::UNKNOWN_AUDIO_STREAM_INFO,
        "UnknownAudioStreamInfo",
    ),
    (TranscodeReasons::DIRECT_PLAY_ERROR, "DirectPlayError"),
    (
        TranscodeReasons::VIDEO_RANGE_TYPE_NOT_SUPPORTED,
        "VideoRangeTypeNotSupported",
    ),
    (
        TranscodeReasons::VIDEO_CODEC_TAG_NOT_SUPPORTED,
        "VideoCodecTagNotSupported",
    ),
    (
        TranscodeReasons::STREAM_COUNT_EXCEEDS_LIMIT,
        "StreamCountExceedsLimit",
    ),
    (
        TranscodeReasons::VIDEO_ROTATION_NOT_SUPPORTED,
        "VideoRotationNotSupported",
    ),
];

/// Returns the PascalCase names of the flags set in `reasons`, ordered by
/// ascending bit position.
///
/// Mirrors C# `TranscodeReasons.GetUniqueFlags()` followed by
/// `Enum.ToString()`, which the stream-builder joins with `,` when writing the
/// `TranscodeReasons` query parameter.
#[must_use]
pub fn transcode_reasons_unique_names(reasons: TranscodeReasons) -> Vec<&'static str> {
    TRANSCODE_REASON_ORDERED_NAMES
        .iter()
        .filter(|(flag, _)| reasons.contains(*flag))
        .map(|(_, name)| *name)
        .collect()
}

/// Reads a `TranscodeReasons` request value: comma-separated flag names, or a
/// number.
///
/// Port of the `Enum.TryParse<TranscodeReason>` call in
/// `EncodingJobInfo.TranscodeReasons`: names match case-sensitively after
/// trimming, and a value it cannot read whole (an unknown name, an empty one,
/// a trailing comma) yields no reasons rather than an error.
#[must_use]
pub fn parse_transcode_reasons(value: &str) -> TranscodeReasons {
    let value = value.trim();
    if let Ok(bits) = value.parse::<i32>() {
        return TranscodeReasons::from_bits_truncate(bits.cast_unsigned());
    }
    value
        .split(',')
        .try_fold(TranscodeReasons::empty(), |reasons, name| {
            let name = name.trim();
            TRANSCODE_REASON_ORDERED_NAMES
                .iter()
                .find(|(_, known)| *known == name)
                .map(|(flag, _)| reasons | *flag)
        })
        .unwrap_or_default()
}

/// The reasons set in `reasons` as the wire list, ordered by ascending bit:
/// what C#'s `JsonFlagEnumConverter` writes for a `TranscodeReason` property
/// such as `TranscodingInfo.TranscodeReasons`.
#[must_use]
pub fn transcode_reason_list(reasons: TranscodeReasons) -> Vec<TranscodeReason> {
    transcode_reasons_unique_names(reasons)
        .into_iter()
        .filter_map(|name| {
            TranscodeReason::deserialize(
                serde::de::value::StrDeserializer::<serde::de::value::Error>::new(name),
            )
            .ok()
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Round-trips an enum through JSON and asserts it serializes to the given
    /// PascalCase string literal.
    fn assert_wire<T>(value: T, expected: &str)
    where
        T: Serialize + serde::de::DeserializeOwned + PartialEq + std::fmt::Debug + Copy,
    {
        let json = serde_json::to_value(value).unwrap();
        assert_eq!(json, serde_json::Value::String(expected.to_owned()));
        let back: T = serde_json::from_value(json).unwrap();
        assert_eq!(back, value);
    }

    #[test]
    fn enum_defaults() {
        assert_eq!(PlayMethod::default(), PlayMethod::Transcode);
        assert_eq!(PlayCommand::default(), PlayCommand::PlayNow);
        assert_eq!(PlaybackOrder::default(), PlaybackOrder::Default);
        assert_eq!(RepeatMode::default(), RepeatMode::RepeatNone);
        assert_eq!(PlaystateCommand::default(), PlaystateCommand::Stop);
    }

    #[test]
    fn play_method_wire_names() {
        assert_wire(PlayMethod::Transcode, "Transcode");
        assert_wire(PlayMethod::DirectStream, "DirectStream");
        assert_wire(PlayMethod::DirectPlay, "DirectPlay");
    }

    #[test]
    fn play_command_wire_names() {
        assert_wire(PlayCommand::PlayNow, "PlayNow");
        assert_wire(PlayCommand::PlayNext, "PlayNext");
        assert_wire(PlayCommand::PlayLast, "PlayLast");
        assert_wire(PlayCommand::PlayInstantMix, "PlayInstantMix");
        assert_wire(PlayCommand::PlayShuffle, "PlayShuffle");
    }

    #[test]
    fn playback_order_and_repeat_mode_wire_names() {
        assert_wire(PlaybackOrder::Default, "Default");
        assert_wire(PlaybackOrder::Shuffle, "Shuffle");
        assert_wire(RepeatMode::RepeatNone, "RepeatNone");
        assert_wire(RepeatMode::RepeatAll, "RepeatAll");
        assert_wire(RepeatMode::RepeatOne, "RepeatOne");
    }

    #[test]
    fn playstate_command_wire_names() {
        assert_wire(PlaystateCommand::Stop, "Stop");
        assert_wire(PlaystateCommand::Pause, "Pause");
        assert_wire(PlaystateCommand::Unpause, "Unpause");
        assert_wire(PlaystateCommand::NextTrack, "NextTrack");
        assert_wire(PlaystateCommand::PreviousTrack, "PreviousTrack");
        assert_wire(PlaystateCommand::Seek, "Seek");
        assert_wire(PlaystateCommand::Rewind, "Rewind");
        assert_wire(PlaystateCommand::FastForward, "FastForward");
        assert_wire(PlaystateCommand::PlayPause, "PlayPause");
    }

    #[test]
    fn general_command_type_wire_names() {
        assert_wire(GeneralCommandType::MoveUp, "MoveUp");
        assert_wire(GeneralCommandType::SetVolume, "SetVolume");
        assert_wire(GeneralCommandType::SetPlaybackOrder, "SetPlaybackOrder");
    }

    #[test]
    fn session_message_type_wire_names() {
        assert_wire(SessionMessageType::ForceKeepAlive, "ForceKeepAlive");
        assert_wire(SessionMessageType::KeepAlive, "KeepAlive");
        assert_wire(SessionMessageType::UserDataChanged, "UserDataChanged");
    }

    #[test]
    fn transcode_reason_wire_names() {
        assert_wire(
            TranscodeReason::ContainerNotSupported,
            "ContainerNotSupported",
        );
        assert_wire(
            TranscodeReason::VideoRotationNotSupported,
            "VideoRotationNotSupported",
        );
    }

    #[test]
    fn transcode_reason_set_serializes_as_json_array() {
        let reasons = vec![
            TranscodeReason::ContainerNotSupported,
            TranscodeReason::AudioIsExternal,
        ];
        let json = serde_json::to_string(&reasons).unwrap();
        assert_eq!(json, r#"["ContainerNotSupported","AudioIsExternal"]"#);
        let back: Vec<TranscodeReason> = serde_json::from_str(&json).unwrap();
        assert_eq!(back, reasons);
    }

    #[test]
    fn every_transcode_reason_maps_to_a_single_bit() {
        // Each reason must lift into exactly one flag, and that flag must be
        // present in the ordered-names table.
        let all = [
            TranscodeReason::ContainerNotSupported,
            TranscodeReason::VideoCodecNotSupported,
            TranscodeReason::AudioCodecNotSupported,
            TranscodeReason::SubtitleCodecNotSupported,
            TranscodeReason::AudioIsExternal,
            TranscodeReason::SecondaryAudioNotSupported,
            TranscodeReason::VideoProfileNotSupported,
            TranscodeReason::VideoLevelNotSupported,
            TranscodeReason::VideoResolutionNotSupported,
            TranscodeReason::VideoBitDepthNotSupported,
            TranscodeReason::VideoFramerateNotSupported,
            TranscodeReason::RefFramesNotSupported,
            TranscodeReason::AnamorphicVideoNotSupported,
            TranscodeReason::InterlacedVideoNotSupported,
            TranscodeReason::AudioChannelsNotSupported,
            TranscodeReason::AudioProfileNotSupported,
            TranscodeReason::AudioSampleRateNotSupported,
            TranscodeReason::AudioBitDepthNotSupported,
            TranscodeReason::ContainerBitrateExceedsLimit,
            TranscodeReason::VideoBitrateNotSupported,
            TranscodeReason::AudioBitrateNotSupported,
            TranscodeReason::UnknownVideoStreamInfo,
            TranscodeReason::UnknownAudioStreamInfo,
            TranscodeReason::DirectPlayError,
            TranscodeReason::VideoRangeTypeNotSupported,
            TranscodeReason::VideoCodecTagNotSupported,
            TranscodeReason::StreamCountExceedsLimit,
            TranscodeReason::VideoRotationNotSupported,
        ];
        for reason in all {
            let flag = TranscodeReasons::from(reason);
            assert_eq!(flag.bits().count_ones(), 1, "{reason:?} is not one bit");
            let names = transcode_reasons_unique_names(flag);
            assert_eq!(names.len(), 1, "{reason:?} not in ordered names");
        }
    }

    #[test]
    fn unique_names_are_ordered_by_ascending_bit() {
        // StreamCountExceedsLimit is bit 26, VideoRangeTypeNotSupported is bit
        // 24 — so the higher-numbered bit sorts later regardless of insertion.
        let reasons = TranscodeReasons::CONTAINER_NOT_SUPPORTED
            | TranscodeReasons::STREAM_COUNT_EXCEEDS_LIMIT
            | TranscodeReasons::VIDEO_RANGE_TYPE_NOT_SUPPORTED;
        let names = transcode_reasons_unique_names(reasons);
        assert_eq!(
            names,
            vec![
                "ContainerNotSupported",
                "VideoRangeTypeNotSupported",
                "StreamCountExceedsLimit",
            ]
        );
    }

    #[test]
    fn unique_names_empty_for_empty_mask() {
        let found = transcode_reasons_unique_names(TranscodeReasons::empty());
        assert!(found.is_empty(), "{found:?}");
    }

    /// `Enum.TryParse<TranscodeReason>` as `EncodingJobInfo.TranscodeReasons`
    /// calls it: all or nothing, case-sensitive, whitespace trimmed.
    #[rstest::rstest]
    #[case("ContainerNotSupported", TranscodeReasons::CONTAINER_NOT_SUPPORTED)]
    #[case(
        "ContainerNotSupported,AudioCodecNotSupported",
        TranscodeReasons::CONTAINER_NOT_SUPPORTED.union(TranscodeReasons::AUDIO_CODEC_NOT_SUPPORTED)
    )]
    #[case(
        " VideoCodecNotSupported , AudioCodecNotSupported ",
        TranscodeReasons::VIDEO_CODEC_NOT_SUPPORTED.union(TranscodeReasons::AUDIO_CODEC_NOT_SUPPORTED)
    )]
    #[case("4", TranscodeReasons::AUDIO_CODEC_NOT_SUPPORTED)]
    #[case("ContainerNotSupported,Bogus", TranscodeReasons::empty())]
    #[case("containernotsupported", TranscodeReasons::empty())]
    #[case("ContainerNotSupported,", TranscodeReasons::empty())]
    #[case(
        "ContainerNotSupported,,AudioCodecNotSupported",
        TranscodeReasons::empty()
    )]
    #[case("", TranscodeReasons::empty())]
    #[case("%%garbage", TranscodeReasons::empty())]
    fn transcode_reasons_parse_as_enum_try_parse_does(
        #[case] value: &str,
        #[case] expected: TranscodeReasons,
    ) {
        assert_eq!(parse_transcode_reasons(value), expected);
    }

    #[test]
    fn every_reason_flag_lists_as_its_wire_reason_in_bit_order() {
        let listed = transcode_reason_list(TranscodeReasons::all());
        assert_eq!(listed.len(), TRANSCODE_REASON_ORDERED_NAMES.len());
        let names: Vec<_> = listed
            .iter()
            .map(|reason| serde_json::to_value(reason).unwrap())
            .collect();
        let expected: Vec<_> = TRANSCODE_REASON_ORDERED_NAMES
            .iter()
            .map(|(_, name)| serde_json::Value::from(*name))
            .collect();
        assert_eq!(names, expected);
        assert_eq!(transcode_reason_list(TranscodeReasons::empty()), []);
    }
}
