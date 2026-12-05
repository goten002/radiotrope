fn main() {
    println!("cargo:rerun-if-changed=build.rs");
    // `free_desktop`: the systems with the Linux desktop's D-Bus, XDG and
    // X11/Wayland, which aren't Linux kernel features. `bsd`: the BSDs.
    // Kept the same as in radiotrope-app's build.rs.
    cfg_aliases::cfg_aliases! {
        bsd: { any(target_os = "freebsd", target_os = "openbsd", target_os = "netbsd", target_os = "dragonfly") },
        free_desktop: { any(target_os = "linux", bsd) },
    }
}
