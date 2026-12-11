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
}
