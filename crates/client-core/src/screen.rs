//! Bounded screen-share settings and ephemeral Gateway negotiation events.
use crate::voice;
use model::Id;

pub const MAX_SOURCES: usize = 64;
pub const MAX_SOURCE_NAME_BYTES: usize = 256;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SourceId {
	/// macOS chooses a display/window only after an explicit Share action.
	SystemPicker,
	/// The Linux desktop chooses the source after an explicit Share action.
	Portal,
	/// Explicit whole-desktop capture on a native X11 session, without a portal.
	X11Desktop,
	Display(u64),
	Window(u64),
}

impl SourceId {
	/// The Linux portal reports the picked display's size before capture starts, so the
	/// capture worker sizes the picture then ([`Settings::fitted_to`]). Other sources of
	/// unknown size never learn it in time.
	pub fn sized_after_pick(self) -> bool {
		matches!(self, Self::Portal)
	}
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Source {
	pub id: SourceId,
	pub name: String,
	/// Native pixel size. Zero means the platform has not reported one yet.
	pub width: u32,
	pub height: u32,
	/// Monitor refresh in hertz. Zero means unknown, which hides 90 and 120 fps.
	pub refresh_hz: u32,
}

/// A share picture the picker can offer. `Source` is the monitor or window's own size.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Resolution {
	Source,
	Preset { width: u32, height: u32 },
}

pub const MAX_SHARE_WIDTH: u32 = 3840;
pub const MAX_SHARE_HEIGHT: u32 = 2160;

/// Whether a share keeps a wide source's own shape within a 4K picture's pixels, so a
/// 5120×1440 display shares at its native size instead of being fitted into 3840×2160 edge
/// by edge. Windows encodes such pictures with HEVC, whose hardware encoders take pictures
/// wider than the 4096 pixels H.264 encoders accept; other platforms keep the edge bound.
pub const WIDE_SHARES: bool = cfg!(target_os = "windows");
/// Largest wide share picture by area: as many pixels as 3840×2160.
pub const MAX_SHARE_PIXELS: u64 = MAX_SHARE_WIDTH as u64 * MAX_SHARE_HEIGHT as u64;
/// Edge bounds of a wide share picture, which must also fit [`MAX_SHARE_PIXELS`].
pub const MAX_WIDE_SHARE_WIDTH: u32 = 7680;
pub const MAX_WIDE_SHARE_HEIGHT: u32 = 4320;

/// Whether a share picture is within this platform's bound.
pub fn picture_fits(width: u32, height: u32) -> bool {
	fits(width, height, WIDE_SHARES)
}

fn fits(width: u32, height: u32, wide: bool) -> bool {
	if wide {
		width <= MAX_WIDE_SHARE_WIDTH
			&& height <= MAX_WIDE_SHARE_HEIGHT
			&& u64::from(width) * u64::from(height) <= MAX_SHARE_PIXELS
	} else {
		width <= MAX_SHARE_WIDTH && height <= MAX_SHARE_HEIGHT
	}
}

/// Smallest to largest, so the quality row reads 480p … 2160p, then Source.
const PRESETS: [Resolution; 5] = [
	Resolution::Preset {
		width: 854,
		height: 480,
	},
	Resolution::Preset {
		width: 1280,
		height: 720,
	},
	Resolution::Preset {
		width: 1920,
		height: 1080,
	},
	Resolution::Preset {
		width: 2560,
		height: 1440,
	},
	Resolution::Preset {
		width: 3840,
		height: 2160,
	},
];

/// Resolutions offered for a source, smallest first and Source last. Like Discord, a
/// preset is an upper bound: a smaller source keeps its native size, never upscaled. A
/// source of unknown size offers them all only when it is sized after the pick
/// (`sized_after_pick`); otherwise it keeps 1080p, 720p, and 480p, without Source.
pub fn offered_resolutions(
	width: u32,
	height: u32,
	sized_after_pick: bool,
) -> impl Iterator<Item = Resolution> {
	let all = (width > 0 && height > 0) || sized_after_pick;
	let source = all.then_some(Resolution::Source);
	let presets = PRESETS.into_iter().filter(move |preset| {
		all || matches!(preset, Resolution::Preset { height, .. } if *height <= 1080)
	});
	presets.chain(source)
}

/// 15, 30, and 60 always. 90 and 120 only when the monitor refreshes at least that fast.
pub fn offered_frame_rates(refresh_hz: u32) -> impl Iterator<Item = u32> {
	[15, 30, 60, 90, 120]
		.into_iter()
		.filter(move |fps| *fps <= 60 || refresh_hz >= *fps)
}

/// Output size for a choice, `None` when the source cannot use it. For a source sized
/// after the pick this is only the bound (Source: the largest share size), which the
/// capture worker narrows with [`Settings::fitted_to`].
pub fn picture(
	resolution: Resolution,
	width: u32,
	height: u32,
	sized_after_pick: bool,
) -> Option<(u32, u32)> {
	picture_for(resolution, width, height, sized_after_pick, WIDE_SHARES)
}

fn picture_for(
	resolution: Resolution,
	width: u32,
	height: u32,
	sized_after_pick: bool,
	wide: bool,
) -> Option<(u32, u32)> {
	let bound = match resolution {
		Resolution::Source => (MAX_SHARE_WIDTH, MAX_SHARE_HEIGHT),
		Resolution::Preset { width, height } => (width, height),
	};
	if width > 0 && height > 0 {
		return if wide && resolution == Resolution::Source {
			fit_wide(width, height)
		} else {
			fit_within(bound, width, height)
		};
	}
	(sized_after_pick || matches!(resolution, Resolution::Preset { height, .. } if height <= 1080))
		.then_some(bound)
}

/// The shortest edge scaling may produce: OpenH264, the software fallback, rejects less.
const MIN_SCALED_EDGE: u32 = 16;

/// A source that fits inside the (even) `bound` keeps its native even size; a larger one
/// is scaled down onto one edge of `bound` at its own aspect ratio, so an ultrawide share
/// is not letterboxed into a 16:9 picture. A sliver keeps an encodable minimum edge.
fn fit_within(bound: (u32, u32), width: u32, height: u32) -> Option<(u32, u32)> {
	let (fitted_width, fitted_height) = if width <= bound.0 && height <= bound.1 {
		(width, height)
	} else {
		// The scaled edge rounds to the nearest even pixel.
		let scaled = |edge: u32, to: u32, from: u32| {
			let (edge, to, from) = (u128::from(edge), u128::from(to), u128::from(from));
			u32::try_from((edge * to + from) / (2 * from) * 2)
				.unwrap_or(0)
				.max(MIN_SCALED_EDGE)
		};
		if u64::from(width) * u64::from(bound.1) >= u64::from(height) * u64::from(bound.0) {
			(bound.0, scaled(height, bound.0, width))
		} else {
			(scaled(width, bound.1, height), bound.1)
		}
	};
	let (fitted_width, fitted_height) = (fitted_width & !1, fitted_height & !1);
	(fitted_width >= 2 && fitted_height >= 2).then_some((fitted_width, fitted_height))
}

/// A wide share's Source picture: the source's own even size when it fits the wide bound,
/// otherwise scaled down at its own aspect ratio until it does.
fn fit_wide(width: u32, height: u32) -> Option<(u32, u32)> {
	let (width, height) = fit_within((MAX_WIDE_SHARE_WIDTH, MAX_WIDE_SHARE_HEIGHT), width, height)?;
	let pixels = u64::from(width) * u64::from(height);
	if pixels <= MAX_SHARE_PIXELS {
		return Some((width, height));
	}
	// Both edges shrink by the same factor, rounded down to even pixels so the scaled
	// picture never exceeds the area bound.
	let scale = (MAX_SHARE_PIXELS as f64 / pixels as f64).sqrt();
	let edge = |edge: u32| ((f64::from(edge) * scale) as u32 & !1).max(MIN_SCALED_EDGE);
	let (width, height) = (edge(width), edge(height));
	fits(width, height, true).then_some((width, height))
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Settings {
	pub source: SourceId,
	pub width: u32,
	pub height: u32,
	pub fps: u32,
	pub cursor: bool,
	/// Share system audio with the screen; call microphone settings are independent.
	pub audio: bool,
	/// The user's bitrate ceiling in bits per second, in place of the one the resolution and
	/// frame rate set; `None` keeps that one.
	pub max_bit_rate: Option<u32>,
}
impl Settings {
	/// Narrows a bound chosen before the pick to the picked source's size, never upscaling.
	pub fn fitted_to(self, width: u32, height: u32) -> Self {
		if width == 0 || height == 0 {
			return self;
		}
		let Some((width, height)) = fit_within((self.width, self.height), width, height) else {
			return self;
		};
		let fitted = Self {
			width,
			height,
			..self
		};
		if fitted.valid() { fitted } else { self }
	}

	/// Shrinks the picture, at its own aspect ratio, until it fits `width`×`height`. An
	/// encoder with tighter limits than the share (H.264 beside a wide HEVC share) uses it.
	pub fn fitted_within(self, width: u32, height: u32) -> Self {
		match fit_within((width & !1, height & !1), self.width, self.height) {
			Some((width, height)) => Self {
				width,
				height,
				..self
			},
			None => self,
		}
	}

	pub fn valid(self) -> bool {
		!matches!(self.source, SourceId::Display(0) | SourceId::Window(0))
			&& self.width >= 2
			&& self.height >= 2
			&& picture_fits(self.width, self.height)
			&& self.width.is_multiple_of(2)
			&& self.height.is_multiple_of(2)
			&& matches!(self.fps, 15 | 30 | 60 | 90 | 120)
	}

	/// The encoder's ceiling; congestion control keeps the stream at or below it.
	pub fn bit_rate(self) -> u32 {
		let range = model::voice_settings::SCREEN_BIT_RATES;
		match self.max_bit_rate {
			Some(chosen) => chosen.clamp(*range.start(), *range.end()),
			None => self.automatic_bit_rate(),
		}
	}

	fn automatic_bit_rate(self) -> u32 {
		let pixels = u64::from(self.width) * u64::from(self.height);
		let base = if pixels <= 854 * 480 {
			2_000_000
		} else if pixels <= 1280 * 720 {
			4_000_000
		} else if pixels <= 1920 * 1080 {
			8_000_000
		} else if pixels >= 3840 * 2160 {
			16_000_000
		} else {
			let scaled = 8_000_000u64 * pixels / (1920 * 1080);
			u32::try_from(scaled.min(12_000_000)).unwrap_or(12_000_000)
		};
		let scale = match self.fps {
			120 => 4,
			90 => 3,
			60 => 2,
			_ => 1,
		};
		base.saturating_mul(scale).min(16_000_000)
	}
}

#[derive(Debug)]
pub enum Event {
	Created {
		rtc_server: Id,
		rtc_channel: Id,
	},
	Server {
		token: Option<voice::Secret>,
		endpoint: Option<String>,
	},
	/// The stream is gone. `reason` names Discord's cause when it sent one we recognise.
	Deleted {
		reason: Option<&'static str>,
	},
	Failed(&'static str),
	/// Discord's latest viewer count for this device's own stream (unofficial `STREAM_UPDATE`).
	Viewers(u16),
}
impl Event {
	pub(crate) fn bytes(&self) -> usize {
		match self {
			Self::Server { token, endpoint } => {
				token.as_ref().map_or(0, voice::Secret::bytes)
					+ endpoint.as_ref().map_or(0, String::capacity)
			}
			_ => 0,
		}
	}
}

#[cfg(test)]
mod tests {
	use super::*;

	#[test]
	fn wide_shares_keep_a_wide_source_within_a_4k_pictures_pixels() {
		let source =
			|width, height, wide| picture_for(Resolution::Source, width, height, false, wide);
		// A 32:9 display keeps its native size where wide shares are on, and is otherwise
		// fitted edge by edge into 3840×2160 as before.
		assert_eq!(source(5120, 1440, true), Some((5120, 1440)));
		assert_eq!(source(5120, 1440, false), Some((3840, 1080)));
		// Over the area bound it shrinks at its own aspect ratio, never past the bound.
		let (width, height) = source(7680, 2160, true).unwrap();
		assert!(u64::from(width) * u64::from(height) <= MAX_SHARE_PIXELS);
		assert!(width % 2 == 0 && height % 2 == 0 && width > 5400 && height > 1500);
		// The shape holds to within the two pixels even rounding may take from an edge.
		assert!((i64::from(width) * 2160 - 7680 * i64::from(height)).abs() < 7680 * 2);
		// Edges above the wide bound are fitted before the area check.
		let (width, height) = source(15360, 1440, true).unwrap();
		assert!(fits(width, height, true) && width <= MAX_WIDE_SHARE_WIDTH);
		// Presets stay edge bounds either way.
		let preset = Resolution::Preset {
			width: 2560,
			height: 1440,
		};
		assert_eq!(
			picture_for(preset, 5120, 1440, false, true),
			Some((2560, 720))
		);
		assert!(fits(5120, 1440, true) && !fits(5120, 1440, false));
		assert!(!fits(5120, 2160, true));
	}

	#[test]
	fn an_encoder_edge_limit_fits_the_picture_at_its_own_shape() {
		let settings = Settings {
			source: SourceId::Display(1),
			width: 5120,
			height: 1440,
			fps: 60,
			cursor: true,
			audio: false,
			max_bit_rate: None,
		};
		let fitted = settings.fitted_within(4096, 4096);
		assert_eq!((fitted.width, fitted.height), (4096, 1152));
		let inside = settings.fitted_within(7680, 4320);
		assert_eq!((inside.width, inside.height), (5120, 1440));
	}
}
