//! .network 文件渲染。纯函数，便于与旧版逐字节对比。

#[derive(Debug, Clone, Default)]
pub struct LinkPlan {
    pub dev: String,
    pub dhcp: bool,
    pub v4: Vec<String>,
    pub v6: Vec<String>,
    pub gateways: Vec<String>,
    pub routes: Vec<String>,
    pub mtu: Option<String>,
}

pub fn render_link(plan: &LinkPlan) -> String {
    let mut s = String::new();
    s.push_str("# 由 Linux 一键配置脚本生成（启用 systemd-networkd）\n");
    s.push_str(&format!(
        "# 迁移前状态：{}\n\n",
        if plan.dhcp { "DHCP" } else { "静态地址" }
    ));
    s.push_str("[Match]\n");
    s.push_str(&format!("Name={}\n\n", plan.dev));
    s.push_str("[Network]\n");

    let mut accept_ra = false;
    if plan.dhcp {
        s.push_str("DHCP=ipv4\n");
        s.push_str("UseDNS=no\n");
        let has_v6 = plan.v6.iter().any(|a| !a.trim().is_empty());
        if has_v6 {
            s.push_str("IPv6AcceptRA=yes\n");
            accept_ra = true;
        } else {
            s.push_str("IPv6AcceptRA=no\n");
        }
    } else {
        for a in plan.v4.iter().chain(plan.v6.iter()) {
            let a = a.trim();
            if !a.is_empty() {
                s.push_str(&format!("Address={a}\n"));
            }
        }
        for g in &plan.gateways {
            let g = g.trim();
            if !g.is_empty() {
                s.push_str(&format!("Gateway={g}\n"));
            }
        }
        s.push_str("DHCP=no\n");
        s.push_str("IPv6AcceptRA=no\n");
    }

    s.push_str("KeepConfiguration=yes\n");

    if let Some(mtu) = &plan.mtu {
        let mtu = mtu.trim();
        if !mtu.is_empty() && mtu != "1500" {
            s.push_str(&format!("\n[Link]\nMTUBytes={mtu}\n"));
        }
    }

    let routes: Vec<&String> = plan
        .routes
        .iter()
        .filter(|r| !r.trim().is_empty())
        .collect();
    if !routes.is_empty() {
        s.push_str("\n# 原有静态路由\n");
        for r in routes {
            let f: Vec<&str> = r.split_whitespace().collect();
            if f.len() < 3 {
                continue;
            }
            let dest = f[0];
            let mut gw = "";
            for i in 1..f.len() {
                if f[i] == "via" {
                    gw = f.get(i + 1).copied().unwrap_or("");
                    break;
                }
            }
            if dest.is_empty() || gw.is_empty() {
                continue;
            }
            s.push_str(&format!("\n[Route]\nDestination={dest}\nGateway={gw}\n"));
        }
    }

    // 段必须放在最后：KeepConfiguration= 属于 [Network]，
    // 写在段后会被归到新段里，静默失效。
    if accept_ra {
        s.push_str("\n[IPv6AcceptRA]\nUseDNS=no\n");
    }
    s
}

#[cfg(test)]
mod tests {
    use super::*;

    fn base() -> LinkPlan {
        LinkPlan {
            dev: "eth0".into(),
            dhcp: false,
            v4: vec!["192.0.2.10/24".into()],
            v6: vec![],
            gateways: vec!["192.0.2.1".into()],
            routes: vec![],
            mtu: None,
        }
    }

    #[test]
    fn static_link() {
        let s = render_link(&base());
        assert!(s.contains("Name=eth0"));
        assert!(s.contains("Address=192.0.2.10/24"));
        assert!(s.contains("Gateway=192.0.2.1"));
        assert!(s.contains("DHCP=no"));
        assert!(s.contains("IPv6AcceptRA=no"));
        assert!(s.contains("KeepConfiguration=yes"));
        assert!(!s.contains("MTUBytes"));
        assert!(!s.contains("[IPv6AcceptRA]"));
    }

    #[test]
    fn dhcp_with_v6_accepts_ra() {
        let mut p = base();
        p.dhcp = true;
        p.v6 = vec!["2001:db8::1/64".into()];
        let s = render_link(&p);
        assert!(s.contains("DHCP=ipv4"));
        assert!(s.contains("UseDNS=no"));
        assert!(s.contains("IPv6AcceptRA=yes"));
        assert!(s.ends_with("[IPv6AcceptRA]\nUseDNS=no\n"));
    }

    #[test]
    fn dhcp_without_v6_no_ra_section() {
        let mut p = base();
        p.dhcp = true;
        let s = render_link(&p);
        assert!(s.contains("IPv6AcceptRA=no"));
        assert!(!s.contains("[IPv6AcceptRA]"));
    }

    #[test]
    fn mtu_only_when_not_default() {
        let mut p = base();
        p.mtu = Some("1500".into());
        assert!(!render_link(&p).contains("MTUBytes"));
        p.mtu = Some("9000".into());
        let s = render_link(&p);
        assert!(s.contains("[Link]\nMTUBytes=9000"));
    }

    #[test]
    fn static_routes_rendered() {
        let mut p = base();
        p.routes = vec!["10.0.0.0/8 via 192.0.2.1 proto static".into()];
        let s = render_link(&p);
        assert!(s.contains("[Route]\nDestination=10.0.0.0/8\nGateway=192.0.2.1"));
    }

    #[test]
    fn ra_section_after_routes() {
        let mut p = base();
        p.dhcp = true;
        p.v6 = vec!["2001:db8::1/64".into()];
        p.routes = vec!["10.0.0.0/8 via 192.0.2.1".into()];
        let s = render_link(&p);
        assert_eq!(
            s.rfind("[IPv6AcceptRA]").unwrap() > s.rfind("[Route]").unwrap(),
            true
        );
    }
}
