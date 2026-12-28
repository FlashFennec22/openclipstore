# OpenClipStore

A small Windows 11 app that keeps text and images you paste into it.

- **Store:** press Ctrl+V in the window, or drop image files onto it.
- **Copy back:** click an item.
- **Delete:** click *Delete* on an item twice, or use *Clear all…*, which asks first.
- **Encrypt:** click *Encryption: off* and choose a password. The app then asks
  for it at every start. There is no way to recover a forgotten password.

Supported images: PNG, JPEG, GIF, WebP, BMP, TIFF, ICO, TGA, QOI and PNM.
Animated GIF, WebP and PNG files play in the list. AVIF, HEIC and SVG are not supported.

## Good to know

- Browsers put only a still picture on the clipboard when you use "Copy image" on
  a GIF. To keep the animation, save the file, then copy it in Explorer or drop it
  onto the window.
- Copying an animation back also offers it as a file, which is what chat apps and
  Explorer accept. This needs a temporary file, so it is not done while encryption
  is on; other programs may then paste only the first frame.
- If the clipboard holds both text and a picture, as it does after copying from
  Excel, the text is stored.

## Storage and encryption

Everything is in `%LOCALAPPDATA%\OpenClipStore\store.dat`, saved after each change.
Set `OPENCLIPSTORE_DIR` to use another folder.

With encryption on, that file is always encrypted, not only after closing
(XChaCha20-Poly1305, with the key derived from the password by Argon2id). Items
copied from an encrypted store are also kept out of the Win+V history and cloud sync.

What it does not protect against:

- Data saved *before* you turned encryption on may still be recoverable from the
  disk or backups.
- While the store is unlocked, its contents are in memory, and other programs can
  read whatever you copy to the clipboard.

## Building

Needs [Rust](https://rustup.rs) with the MSVC build tools.

    cargo build --release      # target\release\openclipstore.exe
    cargo test

To make the installer, build the release and compile the script with
[Inno Setup 6](https://jrsoftware.org/isinfo.php). It ends up in `target\installer`.

    iscc installer\openclipstore.iss

## License

[MIT](LICENSE)

The licenses of everything built into the `.exe` are in
[THIRD-PARTY-LICENSES.txt](THIRD-PARTY-LICENSES.txt). Include that file when you
share the `.exe`, and regenerate it after changing dependencies, using
[cargo-about](https://github.com/EmbarkStudios/cargo-about):

    cargo about generate --locked --fail about.hbs -o THIRD-PARTY-LICENSES.txt
