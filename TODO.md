# TODO

## Drop `patches/`
`patches/` holds `icu_capi` and `mozjs_icu_collator` with their ICU `~2.1` requirement relaxed, because Blitz needs ICU 2.4. Remove it and the `[patch.crates-io]` lines once Servo's SpiderMonkey bindings allow 2.4. Until then, a Servo update that moves `mozjs_sys` needs new versions in `patches/update.sh`.
