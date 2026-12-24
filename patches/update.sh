#!/usr/bin/env bash
# Regenerates patches/: ICU bindings from crates.io with their "~2.1" requirements relaxed.
# Servo and Blitz otherwise can't agree on an ICU version. The source is unchanged.
set -euo pipefail
cd "$(dirname "$0")"

fetch() { # name version sha256
  curl -sfL "https://static.crates.io/crates/$1/$1-$2.crate" -o "$1.crate"
  echo "$3  $1.crate" | sha256sum -c --quiet
  rm -rf "$1" && mkdir "$1"
  tar xzf "$1.crate" -C "$1" --strip-components 1 && rm "$1.crate"
  (cd "$1" && find . -mindepth 1 -maxdepth 1 ! -name src ! -name Cargo.toml ! -name 'LICENSE*' -exec rm -r {} +)
  sed -i -E 's/version = "~2\.1\.[0-9]+"/version = "2.1.1"/; s/version = "~0\.4\.0"/version = "0.7.0"/
    /^\[\[(test|bench|example|bin)\]\]/,/^$/d; /^\[dev-dependencies/,/^$/d; /^\[target\..*dev-dependencies/,/^$/d' "$1/Cargo.toml"
}

fetch icu_capi 2.1.2 7140802b4439ce1108ca1411bf68d7839462eea0e32cf757ff28e43210a8b4c3
fetch mozjs_icu_collator 153.8.0 be53f9fc168e9d48106bd0d04b0b1bc0262c17f692219ac1b6d88001ee60c596
