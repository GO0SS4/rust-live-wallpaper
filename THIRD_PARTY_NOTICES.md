# Third-Party Notices

Полный перечень сторонних компонентов, оригинальные уведомления об авторских правах и тексты лицензий находятся в файле [`THIRD_PARTY_LICENSES.txt`](THIRD_PARTY_LICENSES.txt).

Кратко:

- 21 сторонний Rust-крейт из `Cargo.lock`: MIT / Apache-2.0 / Unlicense / Unicode-3.0 (все совместимы с MIT; в релизе используется выбор MIT, для `unicode-ident` дополнительно Unicode-3.0).
- Rust standard library (MIT OR Apache-2.0) и GNU toolchain runtime (`libgcc` под GCC Runtime Library Exception 3.1) статически слинкованы в exe-сборке для `x86_64-pc-windows-gnu`.
- Точная лицензия MinGW-w64 runtime-объектов в поставке локального Rust GNU toolchain не подтверждена — см. раздел «UNRESOLVED / REQUIRES VERIFICATION» в `THIRD_PARTY_LICENSES.txt`. Для публичных релизов рекомендуется перейти на `x86_64-pc-windows-msvc` либо приложить подтверждённые уведомления MinGW-w64.
- FFmpeg не распространяется вместе с проектом и вызывается как внешняя программа.
- Видео, обои, шрифты и иконки сторонних авторов в репозиторий и релиз не входят.
