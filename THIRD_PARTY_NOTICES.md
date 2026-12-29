# Third-Party Notices

Полный перечень сторонних компонентов, оригинальные уведомления об авторских правах и тексты лицензий находятся в файле [`THIRD_PARTY_LICENSES.txt`](THIRD_PARTY_LICENSES.txt).

Кратко:

- 21 сторонний Rust-крейт из `Cargo.lock`: MIT / Apache-2.0 / Unlicense / Unicode-3.0 (все совместимы с MIT; в релизе используется выбор MIT, для `unicode-ident` дополнительно Unicode-3.0).
- Rust standard library (MIT OR Apache-2.0) и GNU toolchain runtime (`libgcc` под GCC Runtime Library Exception 3.1) статически слинкованы в exe-сборке для `x86_64-pc-windows-gnu`.
- Официальное уведомление MinGW-w64 runtime (`COPYING.MinGW-w64-runtime.txt`, mingw-w64 commit `96f1cb7`, SHA-256 `1db8da07…c79a1f`) включено в `THIRD_PARTY_LICENSES.txt` полностью и закрывает требования MinGW-w64 для бинарного распространения.
- FFmpeg не распространяется вместе с проектом и вызывается как внешняя программа.
- Видео, обои, шрифты и иконки сторонних авторов в репозиторий и релиз не входят.
