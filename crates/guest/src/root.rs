//! How the host tells the init, on the kernel command line, which disks hold
//! an agent's layers, in what order to stack them, how much memory the
//! guest can grow to, where its desktop's compositor is, and whether the
//! agent may call another agent.
//!
//! Each layer is a read-only virtio-blk disk whose serial names it. The
//! kernel command line lists those names, bottom first, so the order comes
//! from the host and never from the order the kernel found the disks in.

/// The kernel command line parameter that lists the layers. A dotted name
/// reads as a module's parameter, so the kernel passes it to no one, and so
/// does the next one.
const PARAMETER: &str = "ap.layers=";
/// The kernel command line parameter that says how much memory the host
/// mapped, when that is more than the guest boots with.
const MEMORY_PARAMETER: &str = "ap.memory=";
/// The kernel command line parameter that names the compositor's program,
/// in a boot with a desktop.
const COMPOSITOR_PARAMETER: &str = "ap.compositor=";
/// The kernel command line parameter that says the agent's `POLICY` allows
/// it to call an agent.
const CALLS_PARAMETER: &str = "ap.calls=";

/// How much of a layer's digest names its disk: all a virtio-blk serial holds.
pub const NAME_LEN: usize = 20;

/// The name of the disk that serves the layer with this digest.
pub fn name(digest: &str) -> &str {
    digest.get(..NAME_LEN).unwrap_or(digest)
}

/// The command line parameter that lists these disk names, bottom first.
pub fn parameter(names: &[&str]) -> String {
    format!("{PARAMETER}{}", names.join(","))
}

/// The disk names the command line lists, bottom first. None when it lists
/// none, and the guest stacks nothing on its first root but a writable layer.
pub fn order(command_line: &str) -> Vec<&str> {
    last_value(command_line, PARAMETER)
        .map(|list| list.split(',').filter(|name| !name.is_empty()).collect())
        .unwrap_or_default()
}

/// The command line parameter that says the host mapped `size` bytes of
/// memory, which the init can grow the guest's memory to.
pub fn memory_parameter(size: usize) -> String {
    format!("{MEMORY_PARAMETER}{size}")
}

/// How much memory the host mapped, as the command line says, if it says.
pub fn mapped_memory(command_line: &str) -> Option<u64> {
    last_value(command_line, MEMORY_PARAMETER).and_then(|size| size.parse().ok())
}

/// The command line parameter that says the desktop's compositor is the
/// program at `path`, which has no space.
pub fn compositor_parameter(path: &str) -> String {
    format!("{COMPOSITOR_PARAMETER}{path}")
}

/// The path of the desktop's compositor, as the command line says, if it
/// says. A boot with no desktop has none.
pub fn compositor(command_line: &str) -> Option<&str> {
    last_value(command_line, COMPOSITOR_PARAMETER).filter(|path| !path.is_empty())
}

/// The command line parameter that says the agent may call an agent.
pub fn calls_parameter() -> String {
    format!("{CALLS_PARAMETER}1")
}

/// Whether the agent may call an agent, as the command line says. A boot
/// that doesn't say so may call none.
pub fn calls(command_line: &str) -> bool {
    last_value(command_line, CALLS_PARAMETER) == Some("1")
}

/// The value of the last word of `command_line` that starts with
/// `parameter`, as the kernel takes the last of a parameter given twice.
fn last_value<'a>(command_line: &'a str, parameter: &str) -> Option<&'a str> {
    command_line
        .split_ascii_whitespace()
        .filter_map(|word| word.strip_prefix(parameter))
        .next_back()
}

/// For each name in `order`, the device that serves it, out of the devices
/// found and their serials. Two layers with one digest may share a name, so
/// each device is used once. Returns the first name with no device.
pub fn devices<'a>(order: &[&'a str], found: &[(String, String)]) -> Result<Vec<String>, &'a str> {
    let mut unused: Vec<&(String, String)> = found.iter().collect();
    order
        .iter()
        .map(|name| {
            let at = unused
                .iter()
                .position(|(_, serial)| serial == name)
                .ok_or(*name)?;
            Ok(unused.remove(at).0.clone())
        })
        .collect()
}

/// overlayfs's options for these lower directories, given bottom first. Its
/// `lowerdir` lists the top first.
pub fn overlay_options(lower: &[String], upper: &str, work: &str) -> String {
    let lower: Vec<&str> = lower.iter().rev().map(String::as_str).collect();
    format!(
        "lowerdir={},upperdir={upper},workdir={work}",
        lower.join(":")
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_order_survives_the_command_line() {
        let line = format!("console=ttyS0 {} reboot=t", parameter(&["b", "a", "c"]));
        assert_eq!(order(&line), ["b", "a", "c"]);
    }

    #[test]
    fn a_command_line_without_layers_lists_none() {
        assert!(order("console=ttyS0 reboot=t").is_empty());
        assert!(order("ap.layers=").is_empty());
        assert!(order("xap.layers=a").is_empty());
    }

    #[test]
    fn the_command_line_gives_the_memory_the_host_mapped() {
        let line = format!("console=ttyS0 {} reboot=t", memory_parameter(2 << 30));
        assert_eq!(mapped_memory(&line), Some(2 << 30));
    }

    #[test]
    fn a_command_line_with_no_memory_maps_nothing_more() {
        assert_eq!(mapped_memory("console=ttyS0 ap.layers=a"), None);
        assert_eq!(mapped_memory("xap.memory=1024"), None);
        assert_eq!(mapped_memory("ap.memory=lots"), None);
    }

    #[test]
    fn the_last_memory_parameter_wins() {
        assert_eq!(mapped_memory("ap.memory=1024 ap.memory=2048"), Some(2048));
    }

    #[test]
    fn the_command_line_names_the_compositor() {
        let line = format!("console=ttyS0 {} reboot=t", compositor_parameter("/a/b"));
        assert_eq!(compositor(&line), Some("/a/b"));
        assert_eq!(compositor("ap.compositor=/a ap.compositor=/b"), Some("/b"));
    }

    #[test]
    fn a_command_line_with_no_compositor_names_none() {
        assert_eq!(compositor("console=ttyS0 ap.memory=1024"), None);
        assert_eq!(compositor("xap.compositor=/a"), None);
        assert_eq!(compositor("ap.compositor="), None);
    }

    #[test]
    fn the_command_line_says_whether_the_agent_may_call_an_agent() {
        let line = format!("console=ttyS0 {} reboot=t", calls_parameter());
        assert!(calls(&line));
        assert!(!calls("console=ttyS0 ap.memory=1024"));
        assert!(!calls("xap.calls=1"));
        assert!(!calls("ap.calls="));
        assert!(!calls("ap.calls=1 ap.calls=0"));
    }

    #[test]
    fn a_name_is_the_start_of_a_digest() {
        let digest = "0123456789abcdef0123456789abcdef";
        assert_eq!(name(digest), "0123456789abcdef0123");
        assert_eq!(name("short"), "short");
    }

    #[test]
    fn devices_follow_the_order_and_not_the_probe() {
        let found = [
            ("vda".to_owned(), "top".to_owned()),
            ("vdb".to_owned(), "bottom".to_owned()),
        ];
        assert_eq!(devices(&["bottom", "top"], &found).unwrap(), ["vdb", "vda"]);
    }

    #[test]
    fn layers_that_share_a_digest_each_get_a_device() {
        let found = [
            ("vda".to_owned(), "same".to_owned()),
            ("vdb".to_owned(), "same".to_owned()),
        ];
        assert_eq!(devices(&["same", "same"], &found).unwrap(), ["vda", "vdb"]);
        assert_eq!(devices(&["same", "same", "same"], &found), Err("same"));
    }

    #[test]
    fn a_layer_with_no_device_is_named() {
        let found = [("vda".to_owned(), "here".to_owned())];
        assert_eq!(devices(&["here", "gone"], &found), Err("gone"));
    }

    #[test]
    fn the_last_layer_is_on_top() {
        let lower = ["/layers/0".to_owned(), "/layers/1".to_owned()];
        assert_eq!(
            overlay_options(&lower, "/upper/upper", "/upper/work"),
            "lowerdir=/layers/1:/layers/0,upperdir=/upper/upper,workdir=/upper/work"
        );
    }
}
