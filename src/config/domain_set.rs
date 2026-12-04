use enum_dispatch::enum_dispatch;
use std::{
    collections::HashSet,
    path::{Path, PathBuf},
    str::FromStr,
};
use url::Url;

use anyhow::{Result, anyhow};

use super::WildcardName;

/// HTTP 订阅缓存目录的默认值；实际路径由 `RuntimeConfig` 的 data-dir/conf-dir
/// 解析后传入，避免服务工作目录不是配置目录时把缓存写到系统目录。
pub const DEFAULT_CACHE_DIR: &str = "data/domain-sets";

fn cache_file(cache_dir: &Path, name: &str) -> PathBuf {
    let safe_name = name
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '-' || c == '_' {
                c
            } else {
                '_'
            }
        })
        .collect::<String>();
    cache_dir.join(format!("{safe_name}.txt"))
}

fn read_cache(cache_dir: &Path, name: &str) -> Option<String> {
    std::fs::read_to_string(cache_file(cache_dir, name)).ok()
}

fn write_cache(cache_dir: &Path, name: &str, text: &str) -> Result<()> {
    let path = cache_file(cache_dir, name);
    // 先写临时文件再原子替换：进程被杀时不会留下半截缓存，
    // 下次启动也不会把截断的列表当成可用规则。
    let tmp = path.with_extension("txt.tmp");
    std::fs::create_dir_all(cache_dir)?;
    std::fs::write(&tmp, text)?;
    std::fs::rename(&tmp, &path)?;
    Ok(())
}

#[enum_dispatch(IDomainSetProvider)]
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DomainSetProvider {
    File(DomainSetFileProvider),
    Http(DomainSetHttpProvider),
}

/// domain-set 的解析结果。
///
/// 普通列表（`List`）只有一个集合；`Adblock` 格式额外携带例外集（`@@||domain^`），
/// 例外集在拦截判断之前查询——命中例外的域名放行，不应用任何 address 规则。
#[enum_dispatch]
pub trait IDomainSetProvider {
    fn name(&self) -> &str;

    fn get_domain_set(&self, cache_dir: &Path) -> Result<HashSet<WildcardName>>;

    /// adblock 格式的例外集；普通列表返回空集。
    fn get_allow_domain_set(&self, cache_dir: &Path) -> Result<HashSet<WildcardName>> {
        let _ = cache_dir;
        Ok(Default::default())
    }

    /// 内容类型（list / adblock），供统计与 WebUI 展示。
    fn get_content_type(&self) -> &DomainSetContentType;
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DomainSetFileProvider {
    pub name: String,
    pub file: PathBuf,
    pub content_type: DomainSetContentType,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DomainSetHttpProvider {
    pub name: String,
    pub url: Url,
    pub interval: Option<usize>,
    pub content_type: DomainSetContentType,
}

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub enum DomainSetContentType {
    #[default]
    List,
    /// AdGuard/ABP 风格的 adblock 语法（`||domain^`、`@@||domain^`、hosts 行）
    Adblock,
}

impl std::fmt::Display for DomainSetContentType {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::List => write!(f, "list"),
            Self::Adblock => write!(f, "adblock"),
        }
    }
}

/// 序列化 domain-set 配置行（托管文件写回用，与 parser 语法一一对应）。
impl std::fmt::Display for DomainSetFileProvider {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "-type {} -name {} -file {}",
            self.content_type,
            self.name,
            self.file.display()
        )
    }
}

impl std::fmt::Display for DomainSetHttpProvider {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "-type {} -name {} -url {}",
            self.content_type, self.name, self.url
        )?;
        if let Some(interval) = self.interval {
            write!(f, " -interval {interval}")?;
        }
        Ok(())
    }
}

impl std::fmt::Display for DomainSetProvider {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::File(p) => write!(f, "{p}"),
            Self::Http(p) => write!(f, "{p}"),
        }
    }
}

impl IDomainSetProvider for DomainSetFileProvider {
    fn name(&self) -> &str {
        self.name.as_str()
    }

    fn get_content_type(&self) -> &DomainSetContentType {
        &self.content_type
    }

    fn get_domain_set(&self, _cache_dir: &Path) -> Result<HashSet<WildcardName>> {
        let text = std::fs::read_to_string(&self.file)?;
        let mut domain_set = HashSet::new();
        match self.content_type {
            DomainSetContentType::List => read_to_domain_set(&text, &mut domain_set),
            DomainSetContentType::Adblock => read_to_domain_set_adblock(&text, &mut domain_set),
        }
        Ok(domain_set)
    }

    fn get_allow_domain_set(&self, _cache_dir: &Path) -> Result<HashSet<WildcardName>> {
        match self.content_type {
            DomainSetContentType::List => Ok(Default::default()),
            DomainSetContentType::Adblock => {
                let text = std::fs::read_to_string(&self.file)?;
                let mut allow = HashSet::new();
                read_adblock_allow_set(&text, &mut allow);
                Ok(allow)
            }
        }
    }
}

impl DomainSetHttpProvider {
    fn parse_block(&self, text: &str) -> HashSet<WildcardName> {
        let mut domain_set = HashSet::new();
        match self.content_type {
            DomainSetContentType::List => read_to_domain_set(text, &mut domain_set),
            DomainSetContentType::Adblock => read_to_domain_set_adblock(text, &mut domain_set),
        }
        domain_set
    }

    fn parse_allow(&self, text: &str) -> HashSet<WildcardName> {
        match self.content_type {
            DomainSetContentType::List => HashSet::new(),
            DomainSetContentType::Adblock => {
                let mut allow = HashSet::new();
                read_adblock_allow_set(text, &mut allow);
                allow
            }
        }
    }

    /// 主动拉取订阅并写入本地缓存。返回拦截规则数。
    /// 只有解析出非空集合才覆盖旧缓存，避免把错误页/半截响应当成新列表。
    /// 网络抖动时最多重试 3 次；全部失败则保留旧缓存。
    pub fn refresh_cache(&self, cache_dir: &Path) -> Result<usize> {
        let mut last_err = None;
        for attempt in 1..=3 {
            match self.try_refresh_cache(cache_dir) {
                Ok(count) => return Ok(count),
                Err(err) => {
                    crate::log::debug!(
                        "domain-set {} refresh attempt {} failed: {err:#}",
                        self.name,
                        attempt
                    );
                    last_err = Some(err);
                    if attempt < 3 {
                        std::thread::sleep(std::time::Duration::from_secs(5));
                    }
                }
            }
        }
        Err(last_err.expect("at least one refresh attempt"))
    }

    fn try_refresh_cache(&self, cache_dir: &Path) -> Result<usize> {
        use crate::infra::http_client::{self, HttpResponse};

        let res = http_client::get(self.url.to_string())?;
        let text = res.text()?;
        let domain_set = self.parse_block(&text);
        if domain_set.is_empty() {
            return Err(anyhow!("empty domain set: {}", self.name));
        }
        write_cache(cache_dir, &self.name, &text)?;
        Ok(domain_set.len())
    }
}

impl IDomainSetProvider for DomainSetHttpProvider {
    fn name(&self) -> &str {
        self.name.as_str()
    }

    fn get_content_type(&self) -> &DomainSetContentType {
        &self.content_type
    }

    fn get_domain_set(&self, cache_dir: &Path) -> Result<HashSet<WildcardName>> {
        let Some(text) = read_cache(cache_dir, &self.name) else {
            // 启动阶段绝不发起 HTTP：系统 DNS 可能反过来依赖 smartdns，
            // 在这里等待网络会形成“smartdns 等 DNS、DNS 等 smartdns”的死锁。
            crate::log::info!(
                "domain-set {} cache missing, waiting for background refresh",
                self.name
            );
            return Ok(HashSet::new());
        };
        Ok(self.parse_block(&text))
    }

    fn get_allow_domain_set(&self, cache_dir: &Path) -> Result<HashSet<WildcardName>> {
        let Some(text) = read_cache(cache_dir, &self.name) else {
            return Ok(HashSet::new());
        };
        Ok(self.parse_allow(&text))
    }
}

fn read_to_domain_set(s: &str, domain_set: &mut HashSet<WildcardName>) {
    for line in s.lines() {
        // 订阅文件常带 UTF-8 BOM；不去掉会让第一行域名解析失败。
        let line = line.trim_start().trim_start_matches('\u{feff}');
        if line.starts_with('#') {
            continue;
        }
        let mut parts = line.split_whitespace();

        if let Some(n) = parts.next().and_then(|n| WildcardName::from_str(n).ok()) {
            domain_set.insert(n);
        }
    }
}

/// 解析 adblock 格式的拦截集：`||domain^` / 裸域名 / hosts 行（`0.0.0.0 domain`）。
/// `@@` 例外行、`##` 元素隐藏、`$` 修饰符、`/regex/`、`|http://` 等浏览器层语法跳过。
fn read_to_domain_set_adblock(s: &str, domain_set: &mut HashSet<WildcardName>) {
    for line in s.lines() {
        for domain in parse_adblock_line(line, false) {
            domain_set.insert(domain);
        }
    }
}

/// 解析 adblock 格式的例外集（`@@||domain^`）。拦截行返回空。
fn read_adblock_allow_set(s: &str, allow_set: &mut HashSet<WildcardName>) {
    for line in s.lines() {
        for domain in parse_adblock_line(line, true) {
            allow_set.insert(domain);
        }
    }
}

/// 解析单行 adblock 规则，产出 0..N 个域名。
///
/// `allow = true` 时只认例外规则（`@@` 前缀），`allow = false` 时只认拦截规则。
/// 拦截规则映射：`||example.com^` → `+.example.com`（子域通配，含裸域）。
/// hosts 行（`0.0.0.0 a.com b.com`）产出全部域名——多域名漏一个就漏拦截。
fn parse_adblock_line(line: &str, allow: bool) -> Vec<WildcardName> {
    let line = line.trim().trim_start_matches('\u{feff}');
    // 注释（`!` 为 ABP 注释、`#` 为 hosts/部分列表注释）与空行
    if line.is_empty() || line.starts_with('!') || line.starts_with('#') {
        return vec![];
    }

    let (is_allow_rule, rest) = if let Some(rest) = line.strip_prefix("@@") {
        (true, rest)
    } else {
        (false, line)
    };
    if is_allow_rule != allow {
        return vec![];
    }

    // `||example.com^`：域锚定拦截（DNS 语义 = 拦截该域及全部子域）
    if let Some(rest) = rest.strip_prefix("||") {
        let domain = rest.split(['^', '|', '/', '$', ':']).next().unwrap_or("");
        return adblock_domain_to_wildcard(domain).into_iter().collect();
    }

    // `|http://...`：URL 前缀规则，DNS 层无 URL，跳过
    if rest.starts_with('|') || rest.contains("://") {
        return vec![];
    }

    // 元素隐藏/过滤规则（`##...`、`#$#...` 等）：浏览器层语法，DNS 层跳过整行
    if rest.contains("##") || rest.contains("#$#") || rest.contains("#%#") || rest.contains("#@#") {
        return vec![];
    }

    // hosts 格式行：`0.0.0.0 example.com`（IP 开头，域名在后续字段，全收）
    if rest
        .split_whitespace()
        .next()
        .is_some_and(|first| first.parse::<std::net::IpAddr>().is_ok())
    {
        return rest
            .split_whitespace()
            .skip(1)
            .filter_map(adblock_domain_to_wildcard)
            .collect();
    }

    // 裸域名或 `example.com^`：等价 `||example.com^`（AGH 对 DNS 拦截同样处理）
    let domain = rest.split(['^', '|', '/', '$', ':']).next().unwrap_or("");
    adblock_domain_to_wildcard(domain).into_iter().collect()
}

/// adblock 域名 → `Default(domain)`（匹配裸域 + 全部子域，与 `||domain^` 语义一致）。
/// 无效（空、含通配符中缀、正则标记）返回 None。
fn adblock_domain_to_wildcard(domain: &str) -> Option<WildcardName> {
    let domain = domain.trim();
    if domain.is_empty() || domain == "*" {
        return None;
    }
    // 跳过正则规则（`/regex/` 整行已被上游分割剔除，此处防御含 `*` 中缀的项）
    if domain.contains('*') {
        return None;
    }
    WildcardName::from_str(&domain.to_lowercase()).ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_parse_adblock_block_rules() {
        let text = "\
! Title: Test List\n\
||example.com^\n\
@@||allowed.com^\n\
||ads.tracker.cn^\n\
0.0.0.0 hosts-blocked.com\n\
127.0.0.1 hosts-blocked2.com\n\
baredomain.com^\n\
##.ad-banner\n\
example.com##div.ad\n\
/regexPattern/\n\
|http://urlrule.com/\n\
$third-party\n\
||modifier.com^$third-party\n\
";
        let mut block = HashSet::new();
        read_to_domain_set_adblock(text, &mut block);
        assert_eq!(
            block,
            [
                "example.com".parse::<WildcardName>().unwrap(),
                "ads.tracker.cn".parse().unwrap(),
                "hosts-blocked.com".parse().unwrap(),
                "hosts-blocked2.com".parse().unwrap(),
                "baredomain.com".parse().unwrap(),
                "modifier.com".parse().unwrap(),
            ]
            .into()
        );
    }

    #[test]
    fn test_parse_adblock_allow_rules() {
        let text = "\
@@||allowed.com^\n\
@@||sub.allowed.org^\n\
||blocked.com^\n\
@@baredomain-allow.com^\n\
";
        let mut allow = HashSet::new();
        read_adblock_allow_set(text, &mut allow);
        assert_eq!(
            allow,
            [
                "allowed.com".parse::<WildcardName>().unwrap(),
                "sub.allowed.org".parse().unwrap(),
                "baredomain-allow.com".parse().unwrap(),
            ]
            .into()
        );
    }

    #[test]
    fn test_cache_file_name_is_sanitized() {
        let root = Path::new("cache");
        assert_eq!(cache_file(root, "AWAvenue"), root.join("AWAvenue.txt"));
        assert_eq!(cache_file(root, "a/b:c"), root.join("a_b_c.txt"));
    }

    #[test]
    fn test_write_cache_replaces_existing_file_atomically() {
        let root = std::env::temp_dir().join(format!(
            "smartdns-domain-set-cache-test-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&root);
        write_cache(&root, "ads", "first.example\n").unwrap();
        write_cache(&root, "ads", "second.example\n").unwrap();

        let text = read_cache(&root, "ads").unwrap();
        assert_eq!(text, "second.example\n");
        assert!(!root.join("ads.txt.tmp").exists());
        assert_eq!(
            text.lines().collect::<Vec<_>>(),
            vec!["second.example"],
            "new content must replace the old cache, not append"
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn test_list_accepts_tabs_and_repeated_spaces() {
        let text = "example.com\tignored.com\n  bar.com   ignored.org\n";
        let mut block = HashSet::new();
        read_to_domain_set(text, &mut block);
        assert_eq!(
            block,
            [
                "example.com".parse::<WildcardName>().unwrap(),
                "bar.com".parse().unwrap(),
            ]
            .into()
        );
    }

    #[test]
    fn test_list_and_adblock_strip_utf8_bom() {
        let mut list = HashSet::new();
        read_to_domain_set("\u{feff}example.com\n", &mut list);
        assert!(list.contains(&"example.com".parse::<WildcardName>().unwrap()));

        let mut adblock = HashSet::new();
        read_to_domain_set_adblock("\u{feff}||bom-blocked.com^\n", &mut adblock);
        assert!(adblock.contains(&"bom-blocked.com".parse::<WildcardName>().unwrap()));
    }

    #[test]
    fn test_adblock_hosts_line_multiple_domains() {
        // hosts 行多域名：全部收录（比 AGH 更宽容，避免漏拦截）
        let text = "0.0.0.0 a.com b.com c.com\n";
        let mut block = HashSet::new();
        read_to_domain_set_adblock(text, &mut block);
        assert!(block.contains(&"a.com".parse::<WildcardName>().unwrap()));
        assert!(block.contains(&"b.com".parse::<WildcardName>().unwrap()));
        assert!(block.contains(&"c.com".parse::<WildcardName>().unwrap()));
    }
}
