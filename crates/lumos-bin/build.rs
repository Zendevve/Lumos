//! Windows resource embedding: brands `lumos.exe` with the app icon
//! (resource ID 1, which GPUI loads for its windows) and VERSIONINFO
//! derived from the workspace version. No-op on non-Windows targets.

fn main() {
    #[cfg(windows)]
    {
        // 0.10.0 -> 0,10,0,0 ; 0.11.0-rc.1 -> 0,11,0,1
        let version = std::env::var("CARGO_PKG_VERSION").unwrap_or_else(|_| "0.10.0".to_string());
        let parts: Vec<&str> = version.split(|c: char| c == '.' || c == '-').collect();
        let numeric: Vec<u32> = parts
            .iter()
            .take(4)
            .map(|p| p.parse::<u32>().unwrap_or(0))
            .collect();
        let mut nums = numeric;
        while nums.len() < 4 {
            nums.push(0);
        }
        let version_num = format!("{},{},{},{}", nums[0], nums[1], nums[2], nums[3]);
        let version_str = format!("L\"{version}\"");

        let macros: Vec<String> = vec![
            format!("LUMOS_VERSION_NUM={version_num}"),
            format!("LUMOS_VERSION_STR={version_str}"),
        ];

        embed_resource::compile(
            "lumos.rc",
            embed_resource::ParamsMacrosAndIncludeDirs(macros, embed_resource::NONE),
        )
        .manifest_optional()
        .unwrap();

        println!("cargo:rerun-if-changed=lumos.rc");
        println!("cargo:rerun-if-changed=../../assets/branding/app-icon.ico");
    }
}
