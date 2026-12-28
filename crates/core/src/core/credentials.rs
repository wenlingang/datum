use crate::core::connection::Connection;
use crate::error::{AppError, AppResult, ErrorKind};
use rust_i18n::t;

/// 后端无关的密钥串抽象,便于测试替换。
pub trait SecretBackend {
    fn set(&self, service: &str, account: &str, secret: &str) -> AppResult<()>;
    fn get(&self, service: &str, account: &str) -> AppResult<Option<String>>;
    fn delete(&self, service: &str, account: &str) -> AppResult<()>;
}

const SERVICE: &str = "com.dbstudio.app";

fn account_key(conn: &Connection) -> String {
    format!("{}:{}", conn.env_label(), conn.id)
}

/// 保存密码:Local 写进 connection 的明文字段;其余环境写进密钥串后端。
/// 返回应持久化到 json 的 connection(明文字段已按规则设置)。
pub fn save_password<B: SecretBackend>(
    backend: &B,
    mut conn: Connection,
    password: &str,
) -> AppResult<Connection> {
    if conn.env.stores_password_in_plaintext() {
        conn.plaintext_password = Some(password.to_string());
    } else {
        conn.plaintext_password = None;
        backend.set(SERVICE, &account_key(&conn), password)?;
    }
    Ok(conn)
}

/// 取密码:Local 从明文字段(缺失则视为空密码,支持无密码/trust 认证);其余从密钥串。
pub fn load_password<B: SecretBackend>(backend: &B, conn: &Connection) -> AppResult<String> {
    if conn.env.stores_password_in_plaintext() {
        Ok(conn.plaintext_password.clone().unwrap_or_default())
    } else {
        backend.get(SERVICE, &account_key(conn))?.ok_or_else(|| {
            AppError::new(
                ErrorKind::Credential,
                t!("core.err.keychain_password_not_found"),
            )
        })
    }
}

/// 删除密码:Local 无需操作(随 json 删除);其余从密钥串删除。
pub fn delete_password<B: SecretBackend>(backend: &B, conn: &Connection) -> AppResult<()> {
    if conn.env.stores_password_in_plaintext() {
        Ok(())
    } else {
        backend.delete(SERVICE, &account_key(conn))
    }
}

fn ssh_account_key(conn: &Connection) -> String {
    format!("ssh:{}:{}", conn.env_label(), conn.id)
}

/// 保存 SSH 密码 / 私钥密码短语:Local 留在 `ssh.secret`;其余写钥匙串并清空该字段。
/// 没有 SSH 配置时不做任何事。
pub fn save_ssh_secret<B: SecretBackend>(
    backend: &B,
    mut conn: Connection,
    secret: &str,
) -> AppResult<Connection> {
    let plaintext = conn.env.stores_password_in_plaintext();
    let account = ssh_account_key(&conn);
    let Some(ssh) = conn.ssh.as_mut() else {
        return Ok(conn);
    };
    if plaintext {
        ssh.secret = Some(secret.to_string());
    } else {
        ssh.secret = None;
        backend.set(SERVICE, &account, secret)?;
    }
    Ok(conn)
}

/// 取 SSH 密钥:Local 从 `ssh.secret`;其余从钥匙串。缺失视为空
/// (无密码短语的私钥、agent 认证都不需要)。
pub fn load_ssh_secret<B: SecretBackend>(backend: &B, conn: &Connection) -> AppResult<String> {
    let Some(ssh) = conn.ssh.as_ref() else {
        return Ok(String::new());
    };
    if conn.env.stores_password_in_plaintext() {
        Ok(ssh.secret.clone().unwrap_or_default())
    } else {
        Ok(backend.get(SERVICE, &ssh_account_key(conn))?.unwrap_or_default())
    }
}

/// 删除 SSH 密钥:Local 无需操作;其余从钥匙串删除(不存在也不报错)。
pub fn delete_ssh_secret<B: SecretBackend>(backend: &B, conn: &Connection) -> AppResult<()> {
    if conn.env.stores_password_in_plaintext() {
        Ok(())
    } else {
        backend.delete(SERVICE, &ssh_account_key(conn))
    }
}

/// 已存的密码:Local 取明文(缺失为空密码);其余取钥匙串,没有这个条目时为 None。
/// 钥匙串读失败(如用户拒绝访问)报错,不当成没有。
pub fn stored_password<B: SecretBackend>(backend: &B, conn: &Connection) -> AppResult<Option<String>> {
    if conn.env.stores_password_in_plaintext() {
        Ok(Some(conn.plaintext_password.clone().unwrap_or_default()))
    } else {
        backend.get(SERVICE, &account_key(conn))
    }
}

/// 编辑连接时改了环境、没重新输入 SSH 密码 / 私钥密码短语:把旧环境存的搬到新环境的存放位置
/// (Local 明文 ↔ 钥匙串;钥匙串的账户名带环境)。旧的为空时不动。
pub fn move_ssh_secret<B: SecretBackend>(backend: &B, conn: Connection, existing: &Connection) -> AppResult<Connection> {
    let secret = load_ssh_secret(backend, existing)?;
    if secret.is_empty() {
        return Ok(conn);
    }
    save_ssh_secret(backend, conn, &secret)
}

pub struct KeyringBackend;
impl SecretBackend for KeyringBackend {
    fn set(&self, service: &str, account: &str, secret: &str) -> AppResult<()> {
        keyring::Entry::new(service, account)
            .and_then(|e| e.set_password(secret))
            .map_err(|e| {
                AppError::new(ErrorKind::Credential, t!("core.err.keychain_write_failed"))
                    .with_detail(e.to_string())
            })
    }
    fn get(&self, service: &str, account: &str) -> AppResult<Option<String>> {
        match keyring::Entry::new(service, account).and_then(|e| e.get_password()) {
            Ok(p) => Ok(Some(p)),
            Err(keyring::Error::NoEntry) => Ok(None),
            Err(e) => Err(AppError::new(
                ErrorKind::Credential,
                t!("core.err.keychain_read_failed"),
            )
            .with_detail(e.to_string())),
        }
    }
    fn delete(&self, service: &str, account: &str) -> AppResult<()> {
        match keyring::Entry::new(service, account).and_then(|e| e.delete_credential()) {
            Ok(()) | Err(keyring::Error::NoEntry) => Ok(()),
            Err(e) => Err(AppError::new(
                ErrorKind::Credential,
                t!("core.err.keychain_delete_failed"),
            )
            .with_detail(e.to_string())),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::core::connection::{DbKind, Env};
    use std::cell::RefCell;
    use std::collections::HashMap;

    #[derive(Default)]
    struct FakeBackend {
        store: RefCell<HashMap<String, String>>,
    }
    impl SecretBackend for FakeBackend {
        fn set(&self, _s: &str, a: &str, secret: &str) -> AppResult<()> {
            self.store.borrow_mut().insert(a.into(), secret.into());
            Ok(())
        }
        fn get(&self, _s: &str, a: &str) -> AppResult<Option<String>> {
            Ok(self.store.borrow().get(a).cloned())
        }
        fn delete(&self, _s: &str, a: &str) -> AppResult<()> {
            self.store.borrow_mut().remove(a);
            Ok(())
        }
    }

    fn conn(env: Env) -> Connection {
        Connection {
            id: "c1".into(),
            name: "n".into(),
            kind: DbKind::Pg,
            env,
            host: "h".into(),
            port: 5432,
            user: "u".into(),
            database: "d".into(),
            plaintext_password: None,
            file_path: None,
            ssl_mode: Default::default(),
            mcp_access: Default::default(),
            ssh: None,
        }
    }

    #[test]
    fn env_change_moves_secrets() {
        let b = FakeBackend::default();
        // Local → Prod:明文搬进钥匙串,配置里不再留明文
        let mut local = save_password(&b, with_ssh(conn(Env::Local)), "pw").unwrap();
        local = save_ssh_secret(&b, local, "s1").unwrap();
        let mut incoming = with_ssh(conn(Env::Prod));
        incoming.ssh.as_mut().unwrap().secret = None;
        let prod = save_password(&b, incoming, &load_password(&b, &local).unwrap()).unwrap();
        let prod = move_ssh_secret(&b, prod, &local).unwrap();
        assert_eq!(prod.plaintext_password, None);
        assert_eq!(prod.ssh.as_ref().unwrap().secret, None);
        assert_eq!(load_password(&b, &prod).unwrap(), "pw");
        assert_eq!(load_ssh_secret(&b, &prod).unwrap(), "s1");
        // Prod → Staging:换到新环境的钥匙串条目,旧条目删掉后新的仍可用
        let staging = save_password(&b, with_ssh(conn(Env::Staging)), &load_password(&b, &prod).unwrap()).unwrap();
        let staging = move_ssh_secret(&b, staging, &prod).unwrap();
        delete_password(&b, &prod).unwrap();
        delete_ssh_secret(&b, &prod).unwrap();
        assert_eq!(load_password(&b, &staging).unwrap(), "pw");
        assert_eq!(load_ssh_secret(&b, &staging).unwrap(), "s1");
        assert_eq!(b.store.borrow().len(), 2);
        // Staging → Local:回到明文
        let back = save_password(&b, with_ssh(conn(Env::Local)), &load_password(&b, &staging).unwrap()).unwrap();
        assert_eq!(back.plaintext_password.as_deref(), Some("pw"));
    }

    #[test]
    fn local_keeps_plaintext_and_skips_keychain() {
        let b = FakeBackend::default();
        let saved = save_password(&b, conn(Env::Local), "pw").unwrap();
        assert_eq!(saved.plaintext_password.as_deref(), Some("pw"));
        assert!(b.store.borrow().is_empty());
        assert_eq!(load_password(&b, &saved).unwrap(), "pw");
    }

    #[test]
    fn local_missing_plaintext_is_empty_password() {
        // 旧连接或无密码的 local 连接:缺明文不再报错,视为空密码
        let b = FakeBackend::default();
        let c = conn(Env::Local); // plaintext_password: None
        assert_eq!(load_password(&b, &c).unwrap(), "");
    }

    #[test]
    fn prod_uses_keychain_and_clears_plaintext() {
        let b = FakeBackend::default();
        let saved = save_password(&b, conn(Env::Prod), "pw").unwrap();
        assert_eq!(saved.plaintext_password, None);
        assert_eq!(b.store.borrow().len(), 1);
        assert_eq!(load_password(&b, &saved).unwrap(), "pw");
    }

    fn with_ssh(mut c: Connection) -> Connection {
        c.ssh = Some(crate::core::connection::SshTunnel {
            host: "bastion".into(),
            port: 22,
            user: "ops".into(),
            ..Default::default()
        });
        c
    }

    #[test]
    fn ssh_secret_local_plaintext_prod_keychain() {
        let b = FakeBackend::default();
        let local = save_ssh_secret(&b, with_ssh(conn(Env::Local)), "s1").unwrap();
        assert_eq!(local.ssh.as_ref().unwrap().secret.as_deref(), Some("s1"));
        assert!(b.store.borrow().is_empty());
        assert_eq!(load_ssh_secret(&b, &local).unwrap(), "s1");

        let prod = save_ssh_secret(&b, with_ssh(conn(Env::Prod)), "s2").unwrap();
        assert_eq!(prod.ssh.as_ref().unwrap().secret, None);
        assert_eq!(load_ssh_secret(&b, &prod).unwrap(), "s2");
        // 与数据库密码分开存
        let prod = save_password(&b, prod, "dbpw").unwrap();
        assert_eq!(load_password(&b, &prod).unwrap(), "dbpw");
        assert_eq!(load_ssh_secret(&b, &prod).unwrap(), "s2");
        delete_ssh_secret(&b, &prod).unwrap();
        assert_eq!(load_ssh_secret(&b, &prod).unwrap(), "");
        assert_eq!(load_password(&b, &prod).unwrap(), "dbpw");
    }

    #[test]
    fn ssh_secret_missing_is_empty_and_no_ssh_is_noop() {
        let b = FakeBackend::default();
        assert_eq!(load_ssh_secret(&b, &with_ssh(conn(Env::Prod))).unwrap(), "");
        let plain = save_ssh_secret(&b, conn(Env::Prod), "x").unwrap();
        assert!(plain.ssh.is_none());
        assert!(b.store.borrow().is_empty());
    }

    #[test]
    fn delete_removes_keychain_entry_for_prod_only() {
        let b = FakeBackend::default();
        let saved = save_password(&b, conn(Env::Prod), "pw").unwrap();
        assert_eq!(b.store.borrow().len(), 1);
        delete_password(&b, &saved).unwrap();
        assert!(b.store.borrow().is_empty());
        // local: no-op, must not error
        let local = save_password(&b, conn(Env::Local), "pw").unwrap();
        assert!(delete_password(&b, &local).is_ok());
    }
}
