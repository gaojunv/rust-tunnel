//! 服务端配置聚合模块：合并 CLI、TOML 文件与环境变量三级配置。

/// CLI 参数定义（Clap）。
pub mod cli;
/// TOML 配置文件结构。
pub mod file;
/// 三级配置合并与校验逻辑。
pub mod merge;
/// 远程接入 配置校验：配置合并与管理 API 两条路径共用的唯一校验器。
pub mod remote_access_validation;

pub use cli::ServerCli;
pub use file::ServerConfigFile;

/// 最终生效的服务端配置（合并后的只读快照，由 `ServerConfig::from_cli` 产出）。
#[derive(Debug, Clone)]
#[allow(
    clippy::struct_excessive_bools,
    reason = "服务端配置聚合各功能开关，布尔字段对应独立特性，拆分反而增加装配复杂度"
)]
pub struct ServerConfig {
    /// 控制通道监听地址。
    pub control_addr: String,
    /// API 服务监听地址。
    pub api_addr: String,
    /// 管理后台密码（None 表示未设置）。
    pub admin_password: Option<String>,
    /// JWT 签名密钥（None 时自动生成）。
    pub jwt_secret: Option<String>,
    /// 客户端接入鉴权 Token（None 表示不校验）。
    pub client_auth_token: Option<String>,
    /// 是否启用控制通道 TLS。
    pub tls: bool,
    /// TLS 证书路径（PEM）。
    pub tls_cert: String,
    /// TLS 私钥路径（PEM）。
    pub tls_key: String,
    /// 日志级别字符串。
    pub log: String,
    /// SQLite 数据库路径。
    pub db_path: String,
    /// 客户端二进制归档目录（CI 按版本落盘 `<dir>/<tag>/`，Web 端下载页只读该目录）。
    pub client_dist_dir: String,
    /// wiki 桌面端安装包归档目录（CI 按版本落盘 `<dir>/<tag>/`，Web 端下载页只读该目录）。
    pub wiki_dist_dir: String,
    /// 是否启用 Shadowsocks。
    pub ss_enabled: bool,
    /// Shadowsocks 监听端口。
    pub ss_port: Option<u16>,
    /// Shadowsocks 加密算法。
    pub ss_cipher: Option<String>,
    /// Shadowsocks 密码。
    pub ss_password: Option<String>,
    /// 是否启用 Trojan。
    pub trojan_enabled: bool,
    /// Trojan 监听端口。
    pub trojan_port: Option<u16>,
    /// Trojan 密码。
    pub trojan_password: Option<String>,
    /// Trojan 认证失败回退地址。
    pub trojan_fallback: String,
    /// 是否启用远程接入会合/中继服务。
    pub remote_access_enabled: bool,
    /// 远程接入会合端口；启用时必填，NAT 探测端口 = 此值 - 1。
    pub remote_access_rendezvous_port: Option<u16>,
    /// 远程接入中继端口；启用时必填。
    pub remote_access_relay_port: Option<u16>,
    /// 下发给客户端的中继地址；空 = 由客户端自定。
    pub remote_access_relay_server: Option<String>,
    /// 是否强制客户端走中继。
    pub remote_access_always_use_relay: bool,
    /// 内网直连场景下作为中继地址下发的本机 IP。
    pub remote_access_local_ip: Option<String>,
    /// 内网判定掩码（IPv4 CIDR，如 192.168.0.0/16）；空 = 不做内网判定。
    pub remote_access_mask: Option<String>,
    /// 远程接入监听器绑定的 IP；`None` = 运行时取默认 `0.0.0.0`。
    pub remote_access_bind_addr: Option<String>,
    /// 是否启用内置 DNS。
    pub dns_enabled: bool,
    /// DNS 监听地址。
    pub dns_bind: String,
    /// Tunnel 域后缀。
    pub dns_tunnel_domain: String,
    /// Mesh 域后缀。
    pub dns_mesh_domain: String,
    /// 是否启用反向代理。
    pub reverse_proxy_enabled: bool,
    /// 反向代理最大连接数。
    pub reverse_proxy_max_connections: u32,
    /// 反向代理连接超时（秒）。
    pub reverse_proxy_connection_timeout: u64,
    /// 反向代理缓冲区大小（字节）。
    pub reverse_proxy_buffer_size: usize,
    /// 是否启用 API TLS。
    pub api_tls: bool,
    /// API TLS 域名。
    pub api_domain: Option<String>,
    /// 是否启用 ACME。
    pub acme_enabled: bool,
    /// ACME 目录地址。
    pub acme_server_url: String,
    /// ACME 证书存储目录。
    pub acme_cert_dir: String,
    /// 是否自动续期。
    pub acme_auto_renew: bool,
    /// 续期检查间隔（小时）。
    pub acme_renewal_check_interval: u64,
    /// 到期前多少天触发续期。
    pub acme_renewal_days_before_expiry: u64,
    /// ACME 注册邮箱。
    pub acme_email: Option<String>,
    /// 是否已同意 ACME 服务条款。
    pub acme_tos_agreed: bool,
}

impl Default for ServerConfig {
    fn default() -> Self {
        Self {
            control_addr: "0.0.0.0:8080".to_string(),
            api_addr: "0.0.0.0:3000".to_string(),
            admin_password: None,
            jwt_secret: None,
            client_auth_token: None,
            tls: true, // TLS enabled by default for security
            tls_cert: "./data/tls/cert.pem".to_string(),
            tls_key: "./data/tls/key.pem".to_string(),
            log: "info".to_string(),
            db_path: "./data/rust-tunnel.db".to_string(),
            client_dist_dir: "./client".to_string(),
            wiki_dist_dir: "./wiki".to_string(),
            ss_enabled: false,
            ss_port: None,
            ss_cipher: None,
            ss_password: None,
            trojan_enabled: false,
            trojan_port: None,
            trojan_password: None,
            trojan_fallback: "127.0.0.1:80".to_string(),
            remote_access_enabled: false,
            remote_access_rendezvous_port: None,
            remote_access_relay_port: None,
            remote_access_relay_server: None,
            remote_access_always_use_relay: false,
            remote_access_local_ip: None,
            remote_access_mask: None,
            remote_access_bind_addr: None,
            dns_enabled: false,
            dns_bind: "0.0.0.0:53".to_string(),
            dns_tunnel_domain: "tunnel.local".to_string(),
            dns_mesh_domain: "mesh.local".to_string(),
            // Reverse Proxy defaults
            reverse_proxy_enabled: false,
            reverse_proxy_max_connections: 10000,
            reverse_proxy_connection_timeout: 30,
            reverse_proxy_buffer_size: 8192,
            // API TLS defaults
            api_tls: false,
            api_domain: None,
            // ACME defaults
            acme_enabled: false,
            acme_server_url: "https://acme-staging-v02.api.letsencrypt.org/directory".to_string(),
            acme_cert_dir: "./data/certs".to_string(),
            acme_auto_renew: true,
            acme_renewal_check_interval: 24,
            acme_renewal_days_before_expiry: 30,
            acme_email: None,
            acme_tos_agreed: false,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_default_config() {
        let config = ServerConfig::default();
        assert_eq!(config.control_addr, "0.0.0.0:8080");
        assert_eq!(config.api_addr, "0.0.0.0:3000");
        assert_eq!(config.log, "info");
        assert!(config.admin_password.is_none());
        assert!(config.jwt_secret.is_none());
        assert!(config.client_auth_token.is_none());
        assert!(config.tls); // TLS enabled by default
        assert_eq!(config.tls_cert, "./data/tls/cert.pem");
        assert_eq!(config.tls_key, "./data/tls/key.pem");
        assert_eq!(config.client_dist_dir, "./client");
        assert_eq!(config.wiki_dist_dir, "./wiki");
        assert!(!config.ss_enabled);
        assert!(config.ss_port.is_none());
        assert!(config.ss_cipher.is_none());
        assert!(config.ss_password.is_none());
        assert!(!config.trojan_enabled);
        assert!(config.trojan_port.is_none());
        assert!(config.trojan_password.is_none());
        assert_eq!(config.trojan_fallback, "127.0.0.1:80");
        assert!(!config.remote_access_enabled);
        assert!(config.remote_access_rendezvous_port.is_none());
        assert!(config.remote_access_relay_port.is_none());
        assert!(!config.remote_access_always_use_relay);
        assert!(config.remote_access_bind_addr.is_none());
        assert!(!config.dns_enabled);
        assert_eq!(config.dns_bind, "0.0.0.0:53");
        assert_eq!(config.dns_tunnel_domain, "tunnel.local");
        assert_eq!(config.dns_mesh_domain, "mesh.local");
    }

    #[test]
    fn test_config_from_cli_no_file() {
        let cli = ServerCli {
            config_file: None,
            control_addr: Some("127.0.0.1:9000".to_string()),
            api_addr: Some("127.0.0.1:9001".to_string()),
            admin_password: Some("secret123".to_string()),
            jwt_secret: Some("test-secret".to_string()),
            client_auth_token: Some("client-secret".to_string()),
            tls: Some(false),
            tls_cert: Some("/custom/cert.pem".to_string()),
            tls_key: Some("/custom/key.pem".to_string()),
            log: Some("debug".to_string()),
            db_path: Some("./test.db".to_string()),
            client_dist_dir: Some("./test-client".to_string()),
            wiki_dist_dir: Some("./test-wiki".to_string()),
            ss_enabled: Some(true),
            ss_port: Some(8388),
            ss_cipher: Some("aes-256-gcm".to_string()),
            ss_password: Some("ss-password".to_string()),
            trojan_enabled: None,
            trojan_port: None,
            trojan_password: None,
            trojan_fallback: None,
            remote_access_enabled: None,
            remote_access_rendezvous_port: None,
            remote_access_relay_port: None,
            remote_access_relay_server: None,
            remote_access_always_use_relay: None,
            remote_access_local_ip: None,
            remote_access_mask: None,
            remote_access_bind_addr: None,
            dns_enabled: None,
            dns_bind: None,
            dns_tunnel_domain: None,
            dns_mesh_domain: None,
            reverse_proxy_enabled: None,
            reverse_proxy_max_connections: None,
            reverse_proxy_connection_timeout: None,
            reverse_proxy_buffer_size: None,
            api_tls: None,
            api_domain: None,
            acme_enabled: None,
            acme_server_url: None,
            acme_cert_dir: None,
            acme_auto_renew: None,
            acme_renewal_check_interval: None,
            acme_renewal_days_before_expiry: None,
            acme_email: None,
            acme_tos_agreed: None,
        };

        let config = ServerConfig::from_cli(cli).unwrap();
        assert_eq!(config.control_addr, "127.0.0.1:9000");
        assert_eq!(config.api_addr, "127.0.0.1:9001");
        assert_eq!(config.admin_password, Some("secret123".into()));
        assert_eq!(config.jwt_secret, Some("test-secret".into()));
        assert_eq!(config.client_auth_token, Some("client-secret".into()));
        assert!(!config.tls);
        assert_eq!(config.tls_cert, "/custom/cert.pem");
        assert_eq!(config.tls_key, "/custom/key.pem");
        assert_eq!(config.log, "debug");
        assert_eq!(config.db_path, "./test.db");
        assert_eq!(config.client_dist_dir, "./test-client");
        assert_eq!(config.wiki_dist_dir, "./test-wiki");
        assert!(config.ss_enabled);
        assert_eq!(config.ss_port, Some(8388));
        assert_eq!(config.ss_cipher, Some("aes-256-gcm".into()));
        assert_eq!(config.ss_password, Some("ss-password".into()));
    }

    #[test]
    fn test_config_clone() {
        let config = ServerConfig {
            control_addr: "127.0.0.1:9000".to_string(),
            api_addr: "127.0.0.1:9001".to_string(),
            admin_password: Some("test".to_string()),
            jwt_secret: Some("secret".to_string()),
            client_auth_token: Some("client-token".to_string()),
            tls: true,
            tls_cert: "./test-cert.pem".to_string(),
            tls_key: "./test-key.pem".to_string(),
            log: "debug".to_string(),
            db_path: "./test.db".to_string(),
            client_dist_dir: "./test-client".to_string(),
            wiki_dist_dir: "./test-wiki".to_string(),
            ss_enabled: true,
            ss_port: Some(8388),
            ss_cipher: Some("aes-256-gcm".to_string()),
            ss_password: Some("test".to_string()),
            trojan_enabled: true,
            trojan_port: Some(443),
            trojan_password: Some("trojan-pass".to_string()),
            trojan_fallback: "127.0.0.1:8080".to_string(),
            remote_access_enabled: true,
            remote_access_rendezvous_port: Some(21116),
            remote_access_relay_port: Some(21117),
            remote_access_relay_server: Some("relay.example.com:21117".to_string()),
            remote_access_always_use_relay: false,
            remote_access_local_ip: Some("192.168.1.10".to_string()),
            remote_access_mask: Some("192.168.0.0/16".to_string()),
            remote_access_bind_addr: None,
            dns_enabled: true,
            dns_bind: "0.0.0.0:53".to_string(),
            dns_tunnel_domain: "tunnel.local".to_string(),
            dns_mesh_domain: "mesh.local".to_string(),
            reverse_proxy_enabled: false,
            reverse_proxy_max_connections: 10000,
            reverse_proxy_connection_timeout: 30,
            reverse_proxy_buffer_size: 8192,
            api_tls: false,
            api_domain: None,
            acme_enabled: false,
            acme_server_url: "https://acme-staging-v02.api.letsencrypt.org/directory".to_string(),
            acme_cert_dir: "./data/certs".to_string(),
            acme_auto_renew: true,
            acme_renewal_check_interval: 24,
            acme_renewal_days_before_expiry: 30,
            acme_email: None,
            acme_tos_agreed: false,
        };

        let cloned = config.clone();
        assert_eq!(config.control_addr, cloned.control_addr);
        assert_eq!(config.api_addr, cloned.api_addr);
        assert_eq!(config.admin_password, cloned.admin_password);
        assert_eq!(config.jwt_secret, cloned.jwt_secret);
        assert_eq!(config.client_auth_token, cloned.client_auth_token);
        assert_eq!(config.tls, cloned.tls);
        assert_eq!(config.tls_cert, cloned.tls_cert);
        assert_eq!(config.tls_key, cloned.tls_key);
        assert_eq!(config.log, cloned.log);
        assert_eq!(config.db_path, cloned.db_path);
        assert_eq!(config.client_dist_dir, cloned.client_dist_dir);
        assert_eq!(config.wiki_dist_dir, cloned.wiki_dist_dir);
        assert_eq!(config.ss_enabled, cloned.ss_enabled);
        assert_eq!(config.ss_port, cloned.ss_port);
        assert_eq!(config.ss_cipher, cloned.ss_cipher);
        assert_eq!(config.ss_password, cloned.ss_password);
        assert_eq!(config.trojan_enabled, cloned.trojan_enabled);
        assert_eq!(config.trojan_port, cloned.trojan_port);
        assert_eq!(config.trojan_password, cloned.trojan_password);
        assert_eq!(config.trojan_fallback, cloned.trojan_fallback);
        assert_eq!(config.remote_access_enabled, cloned.remote_access_enabled);
        assert_eq!(
            config.remote_access_rendezvous_port,
            cloned.remote_access_rendezvous_port
        );
        assert_eq!(
            config.remote_access_relay_port,
            cloned.remote_access_relay_port
        );
        assert_eq!(
            config.remote_access_relay_server,
            cloned.remote_access_relay_server
        );
        assert_eq!(
            config.remote_access_bind_addr,
            cloned.remote_access_bind_addr
        );
        assert_eq!(config.dns_enabled, cloned.dns_enabled);
        assert_eq!(config.dns_bind, cloned.dns_bind);
        assert_eq!(config.dns_tunnel_domain, cloned.dns_tunnel_domain);
        assert_eq!(config.dns_mesh_domain, cloned.dns_mesh_domain);
    }

    #[test]
    fn test_config_file_not_found() {
        let cli = ServerCli {
            config_file: Some("/nonexistent/config.toml".to_string()),
            control_addr: None,
            api_addr: None,
            admin_password: None,
            jwt_secret: None,
            client_auth_token: None,
            tls: None,
            tls_cert: None,
            tls_key: None,
            log: None,
            db_path: None,
            client_dist_dir: None,
            wiki_dist_dir: None,
            ss_enabled: None,
            ss_port: None,
            ss_cipher: None,
            ss_password: None,
            trojan_enabled: None,
            trojan_port: None,
            trojan_password: None,
            trojan_fallback: None,
            remote_access_enabled: None,
            remote_access_rendezvous_port: None,
            remote_access_relay_port: None,
            remote_access_relay_server: None,
            remote_access_always_use_relay: None,
            remote_access_local_ip: None,
            remote_access_mask: None,
            remote_access_bind_addr: None,
            dns_enabled: None,
            dns_bind: None,
            dns_tunnel_domain: None,
            dns_mesh_domain: None,
            reverse_proxy_enabled: None,
            reverse_proxy_max_connections: None,
            reverse_proxy_connection_timeout: None,
            reverse_proxy_buffer_size: None,
            api_tls: None,
            api_domain: None,
            acme_enabled: None,
            acme_server_url: None,
            acme_cert_dir: None,
            acme_auto_renew: None,
            acme_renewal_check_interval: None,
            acme_renewal_days_before_expiry: None,
            acme_email: None,
            acme_tos_agreed: None,
        };

        let result = ServerConfig::from_cli(cli);
        assert!(result.is_err());
        assert!(result.unwrap_err().contains("not found"));
    }

    #[test]
    fn test_ss_config_validation_missing_port() {
        let cli = ServerCli {
            config_file: None,
            control_addr: None,
            api_addr: None,
            admin_password: None,
            jwt_secret: None,
            client_auth_token: None,
            tls: None,
            tls_cert: None,
            tls_key: None,
            log: None,
            db_path: None,
            client_dist_dir: None,
            wiki_dist_dir: None,
            ss_enabled: Some(true),
            ss_port: None,
            ss_cipher: Some("aes-256-gcm".to_string()),
            ss_password: Some("password".to_string()),
            trojan_enabled: None,
            trojan_port: None,
            trojan_password: None,
            trojan_fallback: None,
            remote_access_enabled: None,
            remote_access_rendezvous_port: None,
            remote_access_relay_port: None,
            remote_access_relay_server: None,
            remote_access_always_use_relay: None,
            remote_access_local_ip: None,
            remote_access_mask: None,
            remote_access_bind_addr: None,
            dns_enabled: None,
            dns_bind: None,
            dns_tunnel_domain: None,
            dns_mesh_domain: None,
            reverse_proxy_enabled: None,
            reverse_proxy_max_connections: None,
            reverse_proxy_connection_timeout: None,
            reverse_proxy_buffer_size: None,
            api_tls: None,
            api_domain: None,
            acme_enabled: None,
            acme_server_url: None,
            acme_cert_dir: None,
            acme_auto_renew: None,
            acme_renewal_check_interval: None,
            acme_renewal_days_before_expiry: None,
            acme_email: None,
            acme_tos_agreed: None,
        };

        let result = ServerConfig::from_cli(cli);
        assert!(result.is_err());
        assert!(result.unwrap_err().contains("ss_port is required"));
    }

    #[test]
    fn test_ss_config_validation_invalid_cipher() {
        let cli = ServerCli {
            config_file: None,
            control_addr: None,
            api_addr: None,
            admin_password: None,
            jwt_secret: None,
            client_auth_token: None,
            tls: None,
            tls_cert: None,
            tls_key: None,
            log: None,
            db_path: None,
            client_dist_dir: None,
            wiki_dist_dir: None,
            ss_enabled: Some(true),
            ss_port: Some(8388),
            ss_cipher: Some("invalid-cipher".to_string()),
            ss_password: Some("password".to_string()),
            trojan_enabled: None,
            trojan_port: None,
            trojan_password: None,
            trojan_fallback: None,
            remote_access_enabled: None,
            remote_access_rendezvous_port: None,
            remote_access_relay_port: None,
            remote_access_relay_server: None,
            remote_access_always_use_relay: None,
            remote_access_local_ip: None,
            remote_access_mask: None,
            remote_access_bind_addr: None,
            dns_enabled: None,
            dns_bind: None,
            dns_tunnel_domain: None,
            dns_mesh_domain: None,
            reverse_proxy_enabled: None,
            reverse_proxy_max_connections: None,
            reverse_proxy_connection_timeout: None,
            reverse_proxy_buffer_size: None,
            api_tls: None,
            api_domain: None,
            acme_enabled: None,
            acme_server_url: None,
            acme_cert_dir: None,
            acme_auto_renew: None,
            acme_renewal_check_interval: None,
            acme_renewal_days_before_expiry: None,
            acme_email: None,
            acme_tos_agreed: None,
        };

        let result = ServerConfig::from_cli(cli);
        assert!(result.is_err());
        assert!(result.unwrap_err().contains("Unsupported cipher"));
    }

    #[test]
    fn test_trojan_config_validation_missing_port() {
        let cli = ServerCli {
            config_file: None,
            control_addr: None,
            api_addr: None,
            admin_password: None,
            jwt_secret: None,
            client_auth_token: None,
            tls: None,
            tls_cert: None,
            tls_key: None,
            log: None,
            db_path: None,
            client_dist_dir: None,
            wiki_dist_dir: None,
            ss_enabled: None,
            ss_port: None,
            ss_cipher: None,
            ss_password: None,
            trojan_enabled: Some(true),
            trojan_port: None,
            trojan_password: Some("password".to_string()),
            trojan_fallback: None,
            remote_access_enabled: None,
            remote_access_rendezvous_port: None,
            remote_access_relay_port: None,
            remote_access_relay_server: None,
            remote_access_always_use_relay: None,
            remote_access_local_ip: None,
            remote_access_mask: None,
            remote_access_bind_addr: None,
            dns_enabled: None,
            dns_bind: None,
            dns_tunnel_domain: None,
            dns_mesh_domain: None,
            reverse_proxy_enabled: None,
            reverse_proxy_max_connections: None,
            reverse_proxy_connection_timeout: None,
            reverse_proxy_buffer_size: None,
            api_tls: None,
            api_domain: None,
            acme_enabled: None,
            acme_server_url: None,
            acme_cert_dir: None,
            acme_auto_renew: None,
            acme_renewal_check_interval: None,
            acme_renewal_days_before_expiry: None,
            acme_email: None,
            acme_tos_agreed: None,
        };

        let result = ServerConfig::from_cli(cli);
        assert!(result.is_err());
        assert!(result.unwrap_err().contains("trojan_port is required"));
    }

    #[test]
    fn test_trojan_config_validation_missing_password() {
        let cli = ServerCli {
            config_file: None,
            control_addr: None,
            api_addr: None,
            admin_password: None,
            jwt_secret: None,
            client_auth_token: None,
            tls: None,
            tls_cert: None,
            tls_key: None,
            log: None,
            db_path: None,
            client_dist_dir: None,
            wiki_dist_dir: None,
            ss_enabled: None,
            ss_port: None,
            ss_cipher: None,
            ss_password: None,
            trojan_enabled: Some(true),
            trojan_port: Some(443),
            trojan_password: None,
            trojan_fallback: None,
            remote_access_enabled: None,
            remote_access_rendezvous_port: None,
            remote_access_relay_port: None,
            remote_access_relay_server: None,
            remote_access_always_use_relay: None,
            remote_access_local_ip: None,
            remote_access_mask: None,
            remote_access_bind_addr: None,
            dns_enabled: None,
            dns_bind: None,
            dns_tunnel_domain: None,
            dns_mesh_domain: None,
            reverse_proxy_enabled: None,
            reverse_proxy_max_connections: None,
            reverse_proxy_connection_timeout: None,
            reverse_proxy_buffer_size: None,
            api_tls: None,
            api_domain: None,
            acme_enabled: None,
            acme_server_url: None,
            acme_cert_dir: None,
            acme_auto_renew: None,
            acme_renewal_check_interval: None,
            acme_renewal_days_before_expiry: None,
            acme_email: None,
            acme_tos_agreed: None,
        };

        let result = ServerConfig::from_cli(cli);
        assert!(result.is_err());
        assert!(result.unwrap_err().contains("trojan_password is required"));
    }

    #[test]
    fn test_dns_config_validation_invalid_bind() {
        let cli = ServerCli {
            config_file: None,
            control_addr: None,
            api_addr: None,
            admin_password: None,
            jwt_secret: None,
            client_auth_token: None,
            tls: None,
            tls_cert: None,
            tls_key: None,
            log: None,
            db_path: None,
            client_dist_dir: None,
            wiki_dist_dir: None,
            ss_enabled: None,
            ss_port: None,
            ss_cipher: None,
            ss_password: None,
            trojan_enabled: None,
            trojan_port: None,
            trojan_password: None,
            trojan_fallback: None,
            remote_access_enabled: None,
            remote_access_rendezvous_port: None,
            remote_access_relay_port: None,
            remote_access_relay_server: None,
            remote_access_always_use_relay: None,
            remote_access_local_ip: None,
            remote_access_mask: None,
            remote_access_bind_addr: None,
            dns_enabled: Some(true),
            dns_bind: Some("not-an-address".to_string()),
            dns_tunnel_domain: None,
            dns_mesh_domain: None,
            reverse_proxy_enabled: None,
            reverse_proxy_max_connections: None,
            reverse_proxy_connection_timeout: None,
            reverse_proxy_buffer_size: None,
            api_tls: None,
            api_domain: None,
            acme_enabled: None,
            acme_server_url: None,
            acme_cert_dir: None,
            acme_auto_renew: None,
            acme_renewal_check_interval: None,
            acme_renewal_days_before_expiry: None,
            acme_email: None,
            acme_tos_agreed: None,
        };

        let result = ServerConfig::from_cli(cli);
        assert!(result.is_err());
        assert!(result.unwrap_err().contains("Invalid dns_bind"));
    }

    /// 全部字段为 None 的 CLI 快照，供校验用例用 `..all_none_cli()` 覆盖 remote_access 字段。
    fn all_none_cli() -> ServerCli {
        ServerCli {
            config_file: None,
            control_addr: None,
            api_addr: None,
            admin_password: None,
            jwt_secret: None,
            client_auth_token: None,
            tls: None,
            tls_cert: None,
            tls_key: None,
            log: None,
            db_path: None,
            client_dist_dir: None,
            wiki_dist_dir: None,
            ss_enabled: None,
            ss_port: None,
            ss_cipher: None,
            ss_password: None,
            trojan_enabled: None,
            trojan_port: None,
            trojan_password: None,
            trojan_fallback: None,
            remote_access_enabled: None,
            remote_access_rendezvous_port: None,
            remote_access_relay_port: None,
            remote_access_relay_server: None,
            remote_access_always_use_relay: None,
            remote_access_local_ip: None,
            remote_access_mask: None,
            remote_access_bind_addr: None,
            dns_enabled: None,
            dns_bind: None,
            dns_tunnel_domain: None,
            dns_mesh_domain: None,
            reverse_proxy_enabled: None,
            reverse_proxy_max_connections: None,
            reverse_proxy_connection_timeout: None,
            reverse_proxy_buffer_size: None,
            api_tls: None,
            api_domain: None,
            acme_enabled: None,
            acme_server_url: None,
            acme_cert_dir: None,
            acme_auto_renew: None,
            acme_renewal_check_interval: None,
            acme_renewal_days_before_expiry: None,
            acme_email: None,
            acme_tos_agreed: None,
        }
    }

    #[test]
    fn test_remote_access_config_validation_requires_ports() {
        let cli = ServerCli {
            remote_access_enabled: Some(true),
            ..all_none_cli()
        };
        let result = ServerConfig::from_cli(cli);
        assert!(result.is_err());
        assert!(result
            .unwrap_err()
            .contains("remote_access_rendezvous_port and remote_access_relay_port are required"));
    }

    #[test]
    fn test_remote_access_config_validation_ports_must_differ() {
        let cli = ServerCli {
            remote_access_enabled: Some(true),
            remote_access_rendezvous_port: Some(21116),
            remote_access_relay_port: Some(21116),
            ..all_none_cli()
        };
        let result = ServerConfig::from_cli(cli);
        assert!(result.is_err());
        assert!(result.unwrap_err().contains("must differ"));
    }

    #[test]
    fn test_remote_access_config_validation_rendezvous_port_min() {
        // 会合端口为 1 时 NAT 探测端口为 0，无法绑定，应报错
        let cli = ServerCli {
            remote_access_enabled: Some(true),
            remote_access_rendezvous_port: Some(1),
            remote_access_relay_port: Some(21117),
            ..all_none_cli()
        };
        let result = ServerConfig::from_cli(cli);
        assert!(result.is_err());
        assert!(result.unwrap_err().contains("must be >= 2"));
    }

    #[test]
    fn test_remote_access_config_validation_port_collision_with_ss() {
        let cli = ServerCli {
            ss_enabled: Some(true),
            ss_port: Some(8388),
            ss_cipher: Some("aes-256-gcm".to_string()),
            ss_password: Some("password".to_string()),
            remote_access_enabled: Some(true),
            remote_access_rendezvous_port: Some(8388),
            remote_access_relay_port: Some(21117),
            ..all_none_cli()
        };
        let result = ServerConfig::from_cli(cli);
        assert!(result.is_err());
        assert!(result.unwrap_err().contains("collide with ss_port"));
    }

    #[test]
    fn test_remote_access_config_validation_nat_test_port_collision() {
        // NAT 探测端口 = rendezvous_port - 1 = 8388，与 ss_port 冲突
        let cli = ServerCli {
            ss_enabled: Some(true),
            ss_port: Some(8388),
            ss_cipher: Some("aes-256-gcm".to_string()),
            ss_password: Some("password".to_string()),
            remote_access_enabled: Some(true),
            remote_access_rendezvous_port: Some(8389),
            remote_access_relay_port: Some(8390),
            ..all_none_cli()
        };
        let result = ServerConfig::from_cli(cli);
        assert!(result.is_err());
        assert!(result.unwrap_err().contains("collide with ss_port"));
    }

    #[test]
    fn test_remote_access_config_validation_invalid_mask() {
        let cli = ServerCli {
            remote_access_enabled: Some(true),
            remote_access_rendezvous_port: Some(21116),
            remote_access_relay_port: Some(21117),
            remote_access_mask: Some("192.168.0.0/40".to_string()),
            ..all_none_cli()
        };
        let result = ServerConfig::from_cli(cli);
        assert!(result.is_err());
        assert!(result.unwrap_err().contains("Invalid remote_access_mask"));
    }

    #[test]
    fn test_remote_access_config_validation_invalid_relay_server() {
        let cli = ServerCli {
            remote_access_enabled: Some(true),
            remote_access_rendezvous_port: Some(21116),
            remote_access_relay_port: Some(21117),
            remote_access_relay_server: Some("no-port-here".to_string()),
            ..all_none_cli()
        };
        let result = ServerConfig::from_cli(cli);
        assert!(result.is_err());
        assert!(result
            .unwrap_err()
            .contains("Invalid remote_access_relay_server"));
    }

    #[test]
    fn test_remote_access_config_valid_merges_fields() {
        let cli = ServerCli {
            remote_access_enabled: Some(true),
            remote_access_rendezvous_port: Some(21116),
            remote_access_relay_port: Some(21117),
            remote_access_relay_server: Some("relay.example.com:21117".to_string()),
            remote_access_always_use_relay: Some(true),
            remote_access_local_ip: Some("192.168.1.10".to_string()),
            remote_access_mask: Some("192.168.0.0/16".to_string()),
            ..all_none_cli()
        };
        let config = ServerConfig::from_cli(cli).unwrap();
        assert!(config.remote_access_enabled);
        assert_eq!(config.remote_access_rendezvous_port, Some(21116));
        assert_eq!(config.remote_access_relay_port, Some(21117));
        assert_eq!(
            config.remote_access_relay_server.as_deref(),
            Some("relay.example.com:21117")
        );
        assert!(config.remote_access_always_use_relay);
        assert_eq!(
            config.remote_access_local_ip.as_deref(),
            Some("192.168.1.10")
        );
        assert_eq!(config.remote_access_mask.as_deref(), Some("192.168.0.0/16"));
    }
}
