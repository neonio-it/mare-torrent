//! O Maré instalado no Windows, só para o usuário atual e sem pedir administrador.
//!
//! O executável fica sempre em `%LOCALAPPDATA%\Programs\Mare\Mare.exe`, inclusive depois de
//! atualizar: o firewall do Windows guarda a permissão pelo caminho, então ela continua valendo.

use std::{
    path::{Path, PathBuf},
    process::Command,
};

use anyhow::Context;

/// Abre sem mostrar a janela.
pub const SEGUNDO_PLANO: &str = "--segundo-plano";
/// Espera o Maré anterior fechar, em vez de entregar o pedido a ele.
pub const AGUARDAR: &str = "--aguardar";
pub const DESINSTALAR: &str = "--desinstalar";

fn pasta() -> Option<PathBuf> {
    cfg!(windows).then(dirs::data_local_dir).flatten().map(|d| d.join("Programs").join("Mare"))
}

pub fn executavel() -> Option<PathBuf> {
    Some(pasta()?.join("Mare.exe"))
}

/// Onde a versão nova espera a hora de entrar.
pub fn arquivo_novo() -> Option<PathBuf> {
    Some(pasta()?.join("Mare.nova.exe"))
}

/// Este processo é o Maré instalado?
pub fn instalado() -> bool {
    let (Some(alvo), Ok(eu)) = (executavel(), std::env::current_exe()) else { return false };
    match (alvo.canonicalize(), eu.canonicalize()) {
        (Ok(a), Ok(b)) => a == b,
        _ => false,
    }
}

/// Copia este executável para a pasta de instalação e registra no Windows.
pub fn instalar() -> anyhow::Result<PathBuf> {
    let (Some(pasta), Some(alvo), Some(novo)) = (pasta(), executavel(), arquivo_novo()) else {
        anyhow::bail!("a instalação só existe no Windows");
    };
    std::fs::create_dir_all(&pasta)?;
    if !instalado() {
        std::fs::copy(std::env::current_exe()?, &novo).context("não deu para copiar o Maré")?;
        trocar(&novo, &alvo)?;
    }
    definir_inicio(true)?;
    registrar()?;
    Ok(alvo)
}

/// Põe a versão nova no lugar da atual.
pub fn aplicar_nova() -> anyhow::Result<()> {
    let (Some(alvo), Some(novo)) = (executavel(), arquivo_novo()) else {
        anyhow::bail!("a instalação só existe no Windows");
    };
    trocar(&novo, &alvo)
}

/// O Windows não deixa sobrescrever um executável em uso, mas deixa renomear. Assim a troca
/// funciona com o Maré (ou o `--mcp` de um assistente) ainda aberto.
fn trocar(novo: &Path, alvo: &Path) -> anyhow::Result<()> {
    let antigo = alvo.with_file_name(format!("Mare.antiga-{:08x}.exe", getrandom::u32().unwrap_or(0)));
    let havia = alvo.exists();
    if havia {
        std::fs::rename(alvo, &antigo).context("não deu para tirar a versão atual do lugar")?;
    }
    if let Err(e) = std::fs::rename(novo, alvo) {
        if havia {
            let _ = std::fs::rename(&antigo, alvo);
        }
        return Err(e).context("não deu para pôr a versão nova no lugar");
    }
    let _ = std::fs::remove_file(&antigo);
    Ok(())
}

/// Ao abrir: apaga versões antigas que já não estão em uso e atualiza o registro do Windows.
pub fn arrumar() {
    if !instalado() {
        return;
    }
    let Some(pasta) = pasta() else { return };
    limpar(&pasta);
    let _ = registrar();
}

/// O atalho abre o Maré na pasta de instalação. Trabalhar em outra evita que um arquivo gravado
/// ou procurado sem caminho completo caia ao lado do executável.
pub fn sair_da_pasta() {
    if instalado() && std::env::var_os("MARE_DATA_DIR").is_none()
        && let Some(casa) = dirs::home_dir()
    {
        let _ = std::env::set_current_dir(casa);
    }
}

fn limpar(pasta: &Path) {
    for e in std::fs::read_dir(pasta).into_iter().flatten().flatten() {
        let nome = e.file_name().to_string_lossy().into_owned();
        if nome.starts_with("Mare.antiga-") || nome.starts_with("Mare.nova.") {
            let _ = std::fs::remove_file(e.path());
        }
    }
}

/// Abre o Maré instalado, que espera este fechar.
pub fn abrir_instalado(escondido: bool) -> anyhow::Result<()> {
    let exe = executavel().context("a instalação só existe no Windows")?;
    let mut c = Command::new(exe);
    c.arg(AGUARDAR);
    if escondido {
        c.arg(SEGUNDO_PLANO);
    }
    c.spawn().context("não deu para abrir o Maré instalado")?;
    Ok(())
}

#[cfg(not(windows))]
mod sistema {
    pub fn registrar() -> anyhow::Result<()> {
        Ok(())
    }
    pub fn definir_inicio(_: bool) -> anyhow::Result<()> {
        Ok(())
    }
    pub fn inicia_com_windows() -> bool {
        false
    }
    pub fn desinstalar() -> anyhow::Result<()> {
        anyhow::bail!("a instalação só existe no Windows")
    }
}

#[cfg(windows)]
mod sistema {
    use anyhow::Context;
    use windows::{
        Win32::{
            System::Com::{
                CLSCTX_INPROC_SERVER, COINIT_APARTMENTTHREADED, CoCreateInstance, CoInitializeEx, IPersistFile,
            },
            UI::Shell::{IShellLinkW, ShellLink},
        },
        core::{HSTRING, Interface},
    };
    use windows_registry::CURRENT_USER;

    use super::*;

    const INICIO: &str = r"Software\Microsoft\Windows\CurrentVersion\Run";
    const PROGRAMAS: &str = r"Software\Microsoft\Windows\CurrentVersion\Uninstall\Mare";
    const NOME: &str = "Mare";

    fn atalho() -> Option<PathBuf> {
        Some(dirs::data_dir()?.join(r"Microsoft\Windows\Start Menu\Programs\Maré.lnk"))
    }

    /// Atalho no menu Iniciar e entrada em Configurações → Aplicativos instalados.
    pub fn registrar() -> anyhow::Result<()> {
        let (exe, pasta) = (executavel().context("sem pasta")?, pasta().context("sem pasta")?);
        let icone = pasta.join("Mare.ico");
        std::fs::write(&icone, crate::icone::ico())?;

        let k = CURRENT_USER.create(PROGRAMAS)?;
        k.set_string("DisplayName", "Maré")?;
        k.set_string("DisplayVersion", env!("CARGO_PKG_VERSION"))?;
        k.set_string("Publisher", "Jhonatan Vicentini")?;
        k.set_string("DisplayIcon", icone.to_string_lossy())?;
        k.set_string("InstallLocation", pasta.to_string_lossy())?;
        k.set_string("UninstallString", format!("\"{}\" {DESINSTALAR}", exe.display()))?;
        k.set_u32("NoModify", 1)?;
        k.set_u32("NoRepair", 1)?;

        let atalho = atalho().context("sem menu Iniciar")?;
        if !atalho.exists() {
            criar_atalho(&atalho, &exe, &pasta, &icone)?;
        }
        Ok(())
    }

    fn criar_atalho(atalho: &Path, exe: &Path, pasta: &Path, icone: &Path) -> anyhow::Result<()> {
        // SAFETY: chamadas COM comuns, com textos que vivem até o fim de cada chamada.
        unsafe {
            // Falha se a thread já iniciou o COM de outro jeito, o que também serve.
            let _ = CoInitializeEx(None, COINIT_APARTMENTTHREADED);
            let l: IShellLinkW = CoCreateInstance(&ShellLink, None, CLSCTX_INPROC_SERVER)?;
            l.SetPath(&HSTRING::from(exe))?;
            l.SetWorkingDirectory(&HSTRING::from(pasta))?;
            l.SetIconLocation(&HSTRING::from(icone), 0)?;
            l.SetDescription(&HSTRING::from("Cliente de torrent"))?;
            l.cast::<IPersistFile>()?.Save(&HSTRING::from(atalho), true)?;
        }
        Ok(())
    }

    pub fn definir_inicio(ligado: bool) -> anyhow::Result<()> {
        let k = CURRENT_USER.create(INICIO)?;
        if ligado {
            let exe = executavel().context("sem pasta")?;
            k.set_string(NOME, format!("\"{}\" {SEGUNDO_PLANO}", exe.display()))?;
        } else if k.get_string(NOME).is_ok() {
            k.remove_value(NOME)?;
        }
        Ok(())
    }

    pub fn inicia_com_windows() -> bool {
        CURRENT_USER.open(INICIO).and_then(|k| k.get_string(NOME)).is_ok()
    }

    /// Tira o programa. Torrents, configurações e arquivos baixados ficam.
    pub fn desinstalar() -> anyhow::Result<()> {
        definir_inicio(false)?;
        let _ = CURRENT_USER.remove_tree(PROGRAMAS);
        if let Some(a) = atalho() {
            let _ = std::fs::remove_file(a);
        }
        let (exe, pasta) = (executavel().context("sem pasta")?, pasta().context("sem pasta")?);
        // Este processo costuma ser o próprio Mare.exe instalado: não dá para apagá-lo aberto,
        // então ele vai para a pasta de temporários.
        if std::fs::remove_file(&exe).is_err() && exe.exists() {
            std::fs::rename(&exe, std::env::temp_dir().join(format!("Mare-removido-{}.exe", std::process::id())))
                .context("não deu para apagar o Mare.exe")?;
        }
        limpar(&pasta);
        let _ = std::fs::remove_file(pasta.join("Mare.ico"));
        let _ = std::fs::remove_dir(&pasta);
        Ok(())
    }
}

pub use sistema::{definir_inicio, desinstalar, inicia_com_windows, registrar};

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn troca_e_desfaz_se_a_nova_nao_existe() {
        let p = std::env::temp_dir().join(format!("mare-troca-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&p);
        std::fs::create_dir_all(&p).unwrap();
        let (novo, alvo) = (p.join("Mare.nova.exe"), p.join("Mare.exe"));
        std::fs::write(&alvo, "1").unwrap();
        assert!(trocar(&novo, &alvo).is_err());
        assert_eq!(std::fs::read(&alvo).unwrap(), b"1");

        std::fs::write(&novo, "2").unwrap();
        trocar(&novo, &alvo).unwrap();
        assert_eq!(std::fs::read(&alvo).unwrap(), b"2");
        assert_eq!(std::fs::read_dir(&p).unwrap().count(), 1);
    }
}
