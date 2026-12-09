use anyhow::{bail, ensure, Context, Result};

// Common ICANN multi-label rules; unlisted suffixes use PSL's implicit "*" rule.
const PUBLIC_SUFFIX_RULES: &str = "
ac.uk co.uk gov.uk ltd.uk me.uk net.uk nhs.uk org.uk plc.uk police.uk sch.uk
ac.cn com.cn edu.cn gov.cn net.cn org.cn mil.cn
ah.cn bj.cn cq.cn fj.cn gd.cn gs.cn gz.cn gx.cn ha.cn hb.cn he.cn hi.cn hl.cn
hn.cn jl.cn js.cn jx.cn ln.cn nm.cn nx.cn qh.cn sc.cn sd.cn sh.cn sn.cn
sx.cn tj.cn xj.cn xz.cn yn.cn zj.cn hk.cn mo.cn tw.cn
asn.au com.au edu.au gov.au id.au net.au org.au
ac.jp ad.jp co.jp ed.jp go.jp gr.jp lg.jp ne.jp or.jp
ac.nz co.nz geek.nz gen.nz govt.nz health.nz iwi.nz kiwi.nz maori.nz net.nz org.nz school.nz
com.br net.br org.br gov.br edu.br
com.hk edu.hk gov.hk idv.hk net.hk org.hk
com.tw edu.tw gov.tw idv.tw net.tw org.tw
com.sg edu.sg gov.sg net.sg org.sg per.sg
ac.in co.in edu.in firm.in gen.in gov.in ind.in mil.in net.in nic.in org.in res.in
ac.kr co.kr go.kr ne.kr or.kr re.kr pe.kr
ac.za co.za edu.za gov.za net.za org.za
ac.id biz.id co.id desa.id go.id mil.id my.id net.id or.id sch.id web.id
com.mx edu.mx gob.mx net.mx org.mx
com.tr edu.tr gov.tr net.tr org.tr
com.ar edu.ar gob.ar gov.ar net.ar org.ar
com.my edu.my gov.my net.my org.my
com.ph edu.ph gov.ph net.ph org.ph
com.pl net.pl org.pl com.ua net.ua org.ua
*.ck !www.ck *.sch.uk
*.kawasaki.jp !city.kawasaki.jp *.kitakyushu.jp !city.kitakyushu.jp
*.kobe.jp !city.kobe.jp *.nagoya.jp !city.nagoya.jp
*.sapporo.jp !city.sapporo.jp *.sendai.jp !city.sendai.jp
*.yokohama.jp !city.yokohama.jp
";

pub(super) fn registrable_domain(host: &str) -> Result<String> {
    let host = host.trim_end_matches('.');
    let url::Host::Domain(domain) = url::Host::parse(host).context("invalid domain hostname")?
    else {
        bail!("target has no registrable domain");
    };
    let labels: Vec<_> = domain.split('.').collect();
    ensure!(
        domain.len() <= 253
            && labels.iter().all(|label| !label.is_empty()
                && label.len() <= 63
                && !label.starts_with('-')
                && !label.ends_with('-')
                && label
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b == b'-')),
        "invalid domain hostname"
    );
    let mut suffix_labels = 1;
    for rule in PUBLIC_SUFFIX_RULES.split_whitespace() {
        let (rule, wildcard, exception) = if let Some(rule) = rule.strip_prefix('!') {
            (rule, false, true)
        } else if let Some(rule) = rule.strip_prefix("*.") {
            (rule, true, false)
        } else {
            (rule, false, false)
        };
        if domain != rule
            && !domain
                .strip_suffix(rule)
                .is_some_and(|prefix| prefix.ends_with('.'))
        {
            continue;
        }
        let count = rule.split('.').count();
        if exception {
            suffix_labels = count - 1;
            break;
        }
        if !wildcard || labels.len() > count {
            suffix_labels = suffix_labels.max(count + usize::from(wildcard));
        }
    }
    ensure!(
        labels.len() > suffix_labels,
        "target has no registrable domain"
    );
    Ok(labels[labels.len() - suffix_labels - 1..].join("."))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rdap_uses_registrable_domains_not_full_subdomains() {
        for (host, expected) in [
            ("api.eu.example.com", "example.com"),
            ("EXAMPLE.COM.", "example.com"),
            ("api.example.co.uk", "example.co.uk"),
            ("mail.api.example.com.cn", "example.com.cn"),
            ("api.example.org.uk", "example.org.uk"),
            ("api.example.com.au", "example.com.au"),
            ("api.example.co.jp", "example.co.jp"),
            ("api.example.co.nz", "example.co.nz"),
            ("a.b.school.sch.uk", "b.school.sch.uk"),
            ("a.b.ck", "a.b.ck"),
            ("api.www.ck", "www.ck"),
            ("api.city.kawasaki.jp", "city.kawasaki.jp"),
            ("api.example.test", "example.test"),
            ("www.例子.com.cn", "xn--fsqu00a.com.cn"),
        ] {
            assert_eq!(registrable_domain(host).unwrap(), expected, "{host}");
        }
    }

    #[test]
    fn addresses_public_suffixes_and_invalid_names_have_no_registrable_domain() {
        for host in [
            "",
            "localhost",
            "com",
            "co.uk",
            "org.uk",
            "com.cn",
            "com.au",
            "co.jp",
            "b.ck",
            "127.0.0.1",
            "[::1]",
            "::1",
            "a..com",
            "-a.com",
            "a.com/path",
        ] {
            assert!(registrable_domain(host).is_err(), "{host}");
        }
    }
}
