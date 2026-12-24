//! Pictures agents upload. They come from the one folder the user picked, by plain file name,
//! and are prepared exactly like a picture chosen in the settings screens: pixels are encoded
//! again, so nothing but a picture can leave the folder.
use agent_host::tools::Refusal;
use client_core::{
	agent_changes::{Picture, PictureKind},
	agent_messages::MAX_IMAGE_BYTES,
};
use eframe::egui;
use std::{
	path::{Component, Path, PathBuf},
	sync::{Arc, atomic::AtomicBool, mpsc},
};

/// Changes waiting for their picture; more are refused.
pub const MAX_PREPARING: usize = 4;

pub struct Prepared {
	pub picture: Picture,
	pub preview: Arc<egui::ColorImage>,
}

/// The file an agent named, when that is the name of something directly in the folder.
fn locate(folder: &str, name: &str) -> Option<PathBuf> {
	let mut parts = Path::new(name).components();
	let plain = matches!((parts.next(), parts.next()), (Some(Component::Normal(part)), None) if part == name)
		// Windows reads a colon as a drive or a hidden stream of the file.
		&& !name.contains([':', '/', '\\'])
		&& !name.chars().any(char::is_control)
		&& name.len() <= 255;
	plain.then(|| Path::new(folder).join(name))
}

/// Reads and prepares a picture on a background thread.
pub fn prepare(
	folder: &str,
	name: &str,
	kind: PictureKind,
	ctx: &egui::Context,
	runtime: &tokio::runtime::Runtime,
) -> Result<mpsc::Receiver<Result<Prepared, &'static str>>, Refusal> {
	let path = locate(folder, name).ok_or(Refusal::Invalid(
		"Give only the name of a file directly in the upload folder.",
	))?;
	let (send, receive) = mpsc::sync_channel(1);
	let ctx = ctx.clone();
	runtime.spawn_blocking(move || {
		let _ = send.send(read(&path, kind));
		ctx.request_repaint();
	});
	Ok(receive)
}

fn read(path: &Path, kind: PictureKind) -> Result<Prepared, &'static str> {
	let never = AtomicBool::new(false);
	let (picture, preview) = match kind {
		PictureKind::Icon => {
			let (uri, preview) = crate::group_icon::read(path, 256)?;
			(Picture::DataUri(uri), preview)
		}
		PictureKind::Emoji => {
			let (_, uri, _, preview) = crate::emoji_upload::read(path, &never)?;
			(Picture::DataUri(uri), preview)
		}
		PictureKind::Sticker => {
			let (_, _, png, preview) = crate::sticker_upload::read(path.to_owned(), &never)?;
			(Picture::Png(png), preview)
		}
		PictureKind::Message => {
			let (png, preview) = crate::group_icon::read_message(path, MAX_IMAGE_BYTES)?;
			(Picture::Png(png), preview)
		}
	};
	Ok(Prepared {
		picture,
		preview: Arc::new(preview),
	})
}

#[cfg(test)]
mod tests {
	use super::*;

	#[test]
	fn only_pictures_directly_in_the_folder_can_be_uploaded() {
		let root = std::env::temp_dir().join(format!("serein-uploads-{}", std::process::id()));
		let folder = root.join("shared");
		std::fs::create_dir_all(folder.join("inner")).unwrap();
		let picture = image::DynamicImage::new_rgb8(300, 200);
		for path in [
			folder.join("a.png"),
			root.join("b.png"),
			folder.join("inner/c.png"),
		] {
			picture.save(path).unwrap();
		}
		std::fs::write(folder.join("secret.png"), "not a picture").unwrap();
		let shared = folder.to_str().unwrap();
		for outside in [
			"../b.png",
			"..",
			".",
			"",
			"inner/c.png",
			"inner\\c.png",
			"./a.png",
			"a.png:stream",
			root.join("b.png").to_str().unwrap(),
		] {
			assert!(locate(shared, outside).is_none(), "{outside}");
		}
		let read = |name, kind| read(&locate(shared, name).unwrap(), kind);
		for kind in [PictureKind::Icon, PictureKind::Emoji, PictureKind::Sticker] {
			assert!(read("a.png", kind).is_ok(), "{kind:?}");
			assert!(read("secret.png", kind).is_err());
			assert!(read("inner", kind).is_err());
		}
		// A wide emoji used to be squeezed into a square.
		let emoji = read("a.png", PictureKind::Emoji).ok().unwrap();
		assert_eq!(emoji.preview.resolution(), [128, 85]);
		let _ = std::fs::remove_dir_all(root);
	}
}
