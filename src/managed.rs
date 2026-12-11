//! Company-managed / security software. These must never be disabled, killed or trashed
//! from this tool: doing so can break compliance, VPN or endpoint protection, and on
//! managed Macs it is usually reported to IT.

const MANAGED_PREFIXES: &[&str] = &[
    "com.crowdstrike",
    "com.forcepoint",
    "com.websense",
    "com.catonetworks",
    "com.jamf",
    "com.jamfsoftware",
    "com.microsoft.wdav",
    "com.microsoft.dlp",
    "com.microsoft.intune",
    "com.microsoft.companyportal",
    "com.kandji",
    "io.kandji",
    "com.paloaltonetworks",
    "com.sentinelone",
    "com.zscaler",
    "com.cisco.anyconnect",
    "com.cisco.secureclient",
    "com.netskope",
    "com.sophos",
    "com.cylance",
    "com.carbonblack",
    "com.vmware.carbonblack",
    "com.tanium",
    "com.mosyle",
    "com.addigy",
    "com.absolute",
    "com.apple.managedclient",
    "com.trendmicro",
    "com.eset",
    "com.bitdefender",
    "com.mcafee",
    "com.symantec",
    "com.broadcom",
    "com.fortinet",
    "com.cyberark",
    "com.beyondtrust",
    "com.okta",
    "com.cloudflare.warp",
    "com.manageengine",
    "com.qualys",
    "com.rapid7",
    "com.tenable",
    "com.huntress",
    "com.elastic.endpoint",
    "com.wazuh",
    "com.osquery",
    "com.kolide",
    "com.1e",
    "com.hp.wolf",
    "com.trellix",
];

const MANAGED_WORDS: &[&str] = &[
    "crowdstrike",
    "falcon",
    "forcepoint",
    "websense",
    "cato client",
    "catoclient",
    "jamf",
    "self service",
    "company portal",
    "microsoft defender",
    "intune",
    "kandji",
    "globalprotect",
    "sentinelone",
    "zscaler",
    "anyconnect",
    "cisco secure client",
    "netskope",
    "sophos",
    "cylance",
    "carbon black",
    "tanium",
    "mosyle",
    "forticlient",
    "trend micro",
    "eset endpoint",
    "eset security",
    "mcafee",
    "symantec",
    "trellix",
    "cyberark",
    "qualys",
    "rapid7",
    "nessus",
    "cloudflare warp",
    "osquery",
    "kolide",
    "wazuh",
    // vendors whose bundle ids are in MANAGED_PREFIXES but whose names/paths differ
    "bitdefender",
    "paloaltonetworks",
    "cortex xdr",
    "elastic endpoint",
    "elastic-endpoint",
    "huntress",
    "okta verify",
    "addigy",
    "beyondtrust",
    "manageengine",
    "bromium",
    "hp wolf",
    "trendmicro",
    "secureclient",
    "mdmclient",
    "microsoft/dlp",
    "microsoft/defender",
];

/// Bundle id or launchd label.
pub fn is_managed_id(id: &str) -> bool {
    let l = id.to_ascii_lowercase();
    MANAGED_PREFIXES.iter().any(|p| l.starts_with(p))
}

/// App, process or file name.
pub fn is_managed_name(name: &str) -> bool {
    let l = name.to_ascii_lowercase();
    MANAGED_WORDS.iter().any(|w| l.contains(w))
}

/// CFBundleIdentifier of an .app bundle.
pub fn bundle_id(app: &str) -> Option<String> {
    let v = plist::Value::from_file(format!("{}/Contents/Info.plist", app)).ok()?;
    v.as_dictionary()?
        .get("CFBundleIdentifier")?
        .as_string()
        .map(String::from)
}

/// `Label` of a launchd plist.
fn plist_label(path: &str) -> Option<String> {
    let v = plist::Value::from_file(path).ok()?;
    v.as_dictionary()?
        .get("Label")?
        .as_string()
        .map(String::from)
}

/// A file or folder that belongs to managed software: any path component names a managed
/// vendor or bundle id, the enclosing .app has a managed bundle id, or (for a .plist) its
/// launchd Label is managed. Used before anything is trashed or signalled.
pub fn is_managed_path(path: &str) -> bool {
    if is_managed_name(path) {
        return true;
    }
    let comps: Vec<&str> = path.split('/').filter(|c| !c.is_empty()).collect();
    if comps.iter().any(|c| is_managed_id(c)) {
        return true;
    }
    // innermost enclosing .app bundle (the path itself or an ancestor)
    if let Some(i) = comps.iter().rposition(|c| c.ends_with(".app")) {
        let app = format!("/{}", comps[..=i].join("/"));
        if bundle_id(&app).is_some_and(|b| is_managed_id(&b)) {
            return true;
        }
    }
    path.ends_with(".plist") && plist_label(path).is_some_and(|l| is_managed_id(&l))
}

/// A running process: its name, or its executable's path / bundle.
pub fn is_managed_process(name: &str, exe: &str) -> bool {
    is_managed_name(name) || is_managed_id(name) || (!exe.is_empty() && is_managed_path(exe))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn detects_security_agents() {
        assert!(is_managed_id("com.crowdstrike.falcon.UserAgent"));
        assert!(is_managed_id("com.websense.endpoint.dlp.daemon"));
        assert!(is_managed_name("Falcon.app"));
        assert!(!is_managed_id("com.google.keystone.agent"));
        assert!(!is_managed_name("Slack"));
    }

    #[test]
    fn paths_and_processes() {
        // vendor ids that have no word of their own used to slip through
        assert!(is_managed_process(
            "com.microsoft.dlp.daemon",
            "/Library/Application Support/Microsoft/DLP/com.microsoft.dlp.daemon.app/Contents/MacOS/com.microsoft.dlp.daemon"
        ));
        assert!(is_managed_process(
            "pmd",
            "/Library/Application Support/PaloAltoNetworks/Traps/bin/pmd"
        ));
        assert!(is_managed_process(
            "elastic-endpoint",
            "/Library/Elastic/Endpoint/elastic-endpoint"
        ));
        assert!(is_managed_path("/Applications/Falcon.app"));
        assert!(is_managed_path(
            "/Users/x/Library/LaunchAgents/com.zscaler.tray.plist"
        ));
        assert!(!is_managed_path("/Applications/Slack.app"));
        assert!(!is_managed_process("yt-dlp", "/opt/homebrew/bin/yt-dlp"));
        // bundle id / plist Label read from disk
        let d = tempfile::tempdir().unwrap();
        let app = d.path().join("Innocent.app/Contents");
        std::fs::create_dir_all(&app).unwrap();
        std::fs::write(
            app.join("Info.plist"),
            r#"<?xml version="1.0"?><plist version="1.0"><dict><key>CFBundleIdentifier</key><string>com.sentinelone.agent</string></dict></plist>"#,
        )
        .unwrap();
        let p = d.path().join("Innocent.app");
        assert!(is_managed_path(p.to_str().unwrap()));
        assert!(is_managed_path(
            p.join("Contents/MacOS/x").to_str().unwrap()
        ));
        let pl = d.path().join("agent.plist");
        std::fs::write(
            &pl,
            r#"<?xml version="1.0"?><plist version="1.0"><dict><key>Label</key><string>com.jamf.management.agent</string></dict></plist>"#,
        )
        .unwrap();
        assert!(is_managed_path(pl.to_str().unwrap()));
    }
}
