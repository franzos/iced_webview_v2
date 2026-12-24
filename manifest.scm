(use-modules (guix packages)
             (guix search-paths)
             (gnu packages rust)
             (gnu packages commencement)
             (gnu packages tls)
             (gnu packages base)
             (gnu packages llvm)
             (gnu packages pkg-config)
             (gnu packages freedesktop)
             (gnu packages xdisorg)
             (gnu packages vulkan)
             (gnu packages fontutils)
             (gnu packages gl)
             (gnu packages cmake)
             (gnu packages python)
             (gnu packages assembly)
             (gnu packages gdb))

(define openssl-with-dir
  (package
    (inherit openssl)
    (native-search-paths
     (cons (search-path-specification
            (variable "OPENSSL_DIR")
            (files '("."))
            (file-type 'directory)
            (separator #f))
           (package-native-search-paths openssl)))))

(packages->manifest
 (list rust
       (list rust "cargo")
       rust-analyzer
       gcc-toolchain
       clang-toolchain-21
       pkg-config
       wayland
       wayland-protocols
       libxkbcommon
       vulkan-loader
       fontconfig
       mesa
       gnu-make
       cmake
       python
       nasm
       gdb
       openssl-with-dir))
