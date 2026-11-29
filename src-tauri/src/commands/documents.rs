use std::{
    env, fs,
    io::{self, Read, Seek},
    path::{Path, PathBuf},
    process::{Child, Command, ExitStatus, Output, Stdio},
    thread,
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

use tauri::ipc::Response;
use tauri::Manager;
use thiserror::Error;

const CONVERTIBLE_EXTENSIONS: &[&str] = &[
    "ppt", "pptx", "pps", "ppsx", "pot", "potx", "odp", "doc", "docx", "docm", "dot", "dotx",
    "odt", "rtf", "xls", "xlsx", "xlsm", "ods",
];
const CONVERSION_TIMEOUT: Duration = Duration::from_secs(120);
const CHILD_POLL_INTERVAL: Duration = Duration::from_millis(25);
const CHILD_EXIT_TIMEOUT: Duration = Duration::from_secs(2);

#[derive(Debug, Error)]
enum DocumentImportError {
    #[error("The selected document does not exist: {0}")]
    Missing(String),
    #[error("Unsupported document format. Choose PDF, PowerPoint, Word, OpenDocument, RTF, or an Excel spreadsheet.")]
    Unsupported,
    #[error("The selected document is damaged or its contents do not match its file extension.")]
    InvalidFormat,
    #[error("Could not create the document conversion workspace: {0}")]
    Workspace(#[source] io::Error),
    #[error("FellowShow's bundled document converter is missing. Reinstall FellowShow, then try again. PDFs can still be imported directly.")]
    LibreOfficeUnavailable,
    #[cfg(target_os = "windows")]
    #[error("Microsoft Office could not convert the document to PDF: {0}")]
    MicrosoftOfficeConversionFailed(String),
    #[error("Could not start the document converter: {0}")]
    ConverterStart(#[source] io::Error),
    #[error("Could not wait for the document converter: {0}")]
    ConverterWait(#[source] io::Error),
    #[error("Conversion timed out after {} seconds", .0.as_secs())]
    ConversionTimedOut(Duration),
    #[error("LibreOffice could not convert the document to PDF: {0}")]
    ConversionFailed(String),
    #[error("LibreOffice finished without creating a PDF.")]
    OutputMissing,
    #[error("Could not read the converted document: {0}")]
    Read(#[source] io::Error),
}

struct ConversionWorkspace {
    root: PathBuf,
}

impl ConversionWorkspace {
    fn create() -> Result<Self, DocumentImportError> {
        let unique = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos();
        let root = env::temp_dir().join(format!(
            "fellowshow-document-{}-{unique}",
            std::process::id()
        ));
        fs::create_dir_all(root.join("output"))
            .and_then(|()| fs::create_dir_all(root.join("profile")))
            .map_err(DocumentImportError::Workspace)?;
        Ok(Self { root })
    }

    fn output_dir(&self) -> PathBuf {
        self.root.join("output")
    }

    fn profile_dir(&self) -> PathBuf {
        self.root.join("profile")
    }
}

impl Drop for ConversionWorkspace {
    fn drop(&mut self) {
        if let Err(error) = fs::remove_dir_all(&self.root) {
            log::warn!(
                "Could not remove document conversion workspace {}: {error}",
                self.root.display()
            );
        }
    }
}

#[tauri::command]
pub async fn prepare_presentation_document(
    app: tauri::AppHandle,
    path: String,
) -> Result<Response, String> {
    let resource_dir = app.path().resource_dir().ok();
    let pdf = tauri::async_runtime::spawn_blocking(move || {
        prepare_document(Path::new(&path), resource_dir.as_deref())
    })
    .await
    .map_err(|error| format!("Document import stopped unexpectedly: {error}"))?
    .map_err(|error| error.to_string())?;
    Ok(Response::new(pdf))
}

fn prepare_document(
    path: &Path,
    resource_dir: Option<&Path>,
) -> Result<Vec<u8>, DocumentImportError> {
    if !path.is_file() {
        return Err(DocumentImportError::Missing(path.display().to_string()));
    }

    let extension = path
        .extension()
        .and_then(|extension| extension.to_str())
        .map(str::to_ascii_lowercase)
        .ok_or(DocumentImportError::Unsupported)?;

    if extension == "pdf" {
        return fs::read(path).map_err(DocumentImportError::Read);
    }
    if !CONVERTIBLE_EXTENSIONS.contains(&extension.as_str()) {
        return Err(DocumentImportError::Unsupported);
    }
    validate_office_format(path, &extension)?;

    #[cfg(target_os = "windows")]
    if microsoft_office_application(&extension).is_some() {
        match convert_with_libreoffice(path, resource_dir) {
            Ok(pdf) => return Ok(pdf),
            Err(DocumentImportError::LibreOfficeUnavailable) => {
                return convert_with_microsoft_office(path, &extension);
            }
            Err(libreoffice_error) => return Err(libreoffice_error),
        }
    }

    convert_with_libreoffice(path, resource_dir)
}

fn validate_office_format(path: &Path, extension: &str) -> Result<(), DocumentImportError> {
    if !matches!(
        extension,
        "docx"
            | "docm"
            | "dotx"
            | "pptx"
            | "ppsx"
            | "potx"
            | "xlsx"
            | "xlsm"
            | "odt"
            | "odp"
            | "ods"
    ) {
        return Ok(());
    }
    // LibreOffice can silently open a damaged Office file as plain text.
    // These formats must be ZIP packages before format detection is allowed.
    let mut header = [0; 4];
    let mut file = fs::File::open(path).map_err(DocumentImportError::Read)?;
    match file.read_exact(&mut header) {
        Ok(()) if header == *b"PK\x03\x04" => Ok(()),
        Ok(()) => Err(DocumentImportError::InvalidFormat),
        Err(error) if error.kind() == io::ErrorKind::UnexpectedEof => {
            Err(DocumentImportError::InvalidFormat)
        }
        Err(error) => Err(DocumentImportError::Read(error)),
    }
}

fn run_converter(
    command: &mut Command,
    workspace: &ConversionWorkspace,
) -> Result<Output, DocumentImportError> {
    // Files keep inherited output handles from blocking the converter or the reader.
    let mut stdout =
        tempfile::tempfile_in(&workspace.root).map_err(DocumentImportError::Workspace)?;
    let mut stderr =
        tempfile::tempfile_in(&workspace.root).map_err(DocumentImportError::Workspace)?;
    command
        .stdin(Stdio::null())
        .stdout(stdout.try_clone().map_err(DocumentImportError::Workspace)?)
        .stderr(stderr.try_clone().map_err(DocumentImportError::Workspace)?);
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        command.process_group(0);
    }

    let child = command
        .spawn()
        .map_err(DocumentImportError::ConverterStart)?;
    let status = wait_for_conversion(child, CONVERSION_TIMEOUT)?;
    let mut output = Output {
        status,
        stdout: Vec::new(),
        stderr: Vec::new(),
    };
    if !status.success() {
        stdout
            .rewind()
            .and_then(|()| stdout.read_to_end(&mut output.stdout))
            .map_err(DocumentImportError::Read)?;
        stderr
            .rewind()
            .and_then(|()| stderr.read_to_end(&mut output.stderr))
            .map_err(DocumentImportError::Read)?;
    }
    Ok(output)
}

fn poll_child(child: &mut Child, timeout: Duration) -> io::Result<Option<ExitStatus>> {
    let start = Instant::now();
    loop {
        if let Some(status) = child.try_wait()? {
            return Ok(Some(status));
        }
        let remaining = timeout.saturating_sub(start.elapsed());
        if remaining.is_zero() {
            return Ok(None);
        }
        thread::sleep(remaining.min(CHILD_POLL_INTERVAL));
    }
}

fn wait_for_conversion(
    mut child: Child,
    timeout: Duration,
) -> Result<ExitStatus, DocumentImportError> {
    let error = match poll_child(&mut child, timeout) {
        Ok(Some(status)) => return Ok(status),
        Ok(None) => DocumentImportError::ConversionTimedOut(timeout),
        Err(error) => DocumentImportError::ConverterWait(error),
    };

    if let Err(error) = kill_converter_tree(child.id()) {
        log::warn!("Could not stop the document converter process tree: {error}");
    }
    if let Err(stop_error) = kill_and_reap(child) {
        log::warn!("Could not stop or reap the document converter: {stop_error}");
    }
    Err(error)
}

fn kill_and_reap(mut child: Child) -> io::Result<()> {
    let kill_result = child.kill();
    let error = match poll_child(&mut child, CHILD_EXIT_TIMEOUT) {
        Ok(Some(_)) => return Ok(()),
        Ok(None) => kill_result.err().unwrap_or_else(|| {
            io::Error::new(
                io::ErrorKind::TimedOut,
                "Process did not exit after termination",
            )
        }),
        Err(error) => error,
    };

    // Termination can be delayed by pending I/O. Reap it without holding up the batch.
    thread::Builder::new()
        .name("document-converter-reaper".into())
        .spawn(move || {
            if let Err(error) = child.wait() {
                log::warn!("Could not reap the document converter process: {error}");
            }
        })?;
    Err(error)
}

#[cfg(unix)]
fn kill_converter_tree(pid: u32) -> io::Result<()> {
    unsafe extern "C" {
        fn kill(pid: std::ffi::c_int, signal: std::ffi::c_int) -> std::ffi::c_int;
    }
    const SIGKILL: std::ffi::c_int = 9;
    let group = i32::try_from(pid).map_err(io::Error::other)?;
    // SAFETY: The converter was spawned in its own process group with ID equal to its PID.
    if unsafe { kill(-group, SIGKILL) } == 0 {
        Ok(())
    } else {
        Err(io::Error::last_os_error())
    }
}

#[cfg(target_os = "windows")]
fn kill_converter_tree(pid: u32) -> io::Result<()> {
    use std::os::windows::process::CommandExt;

    const CREATE_NO_WINDOW: u32 = 0x0800_0000;
    const TASKKILL_TIMEOUT: Duration = Duration::from_secs(5);
    let system_root =
        env::var_os("SystemRoot").ok_or_else(|| io::Error::other("SystemRoot is missing"))?;
    let mut taskkill = Command::new(PathBuf::from(system_root).join("System32/taskkill.exe"))
        .args(["/F", "/T", "/PID", &pid.to_string()])
        .creation_flags(CREATE_NO_WINDOW)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()?;

    let error = match poll_child(&mut taskkill, TASKKILL_TIMEOUT) {
        Ok(Some(status)) if status.success() => return Ok(()),
        Ok(Some(status)) => return Err(io::Error::other(format!("taskkill exited with {status}"))),
        Ok(None) => io::Error::new(io::ErrorKind::TimedOut, "taskkill timed out"),
        Err(error) => error,
    };
    kill_and_reap(taskkill)?;
    Err(error)
}

fn convert_with_libreoffice(
    path: &Path,
    resource_dir: Option<&Path>,
) -> Result<Vec<u8>, DocumentImportError> {
    let workspace = ConversionWorkspace::create()?;
    let output_dir = workspace.output_dir();
    let profile_argument = format!(
        "-env:UserInstallation={}",
        file_url(&workspace.profile_dir())
    );
    let mut found_executable = false;

    for executable in libreoffice_candidates(resource_dir) {
        let mut command = Command::new(&executable);
        command
            .arg("--headless")
            .arg("--nologo")
            .arg("--nodefault")
            .arg(&profile_argument)
            .arg("--convert-to")
            .arg("pdf")
            .arg("--outdir")
            .arg(&output_dir)
            .arg(path);

        let output = match run_converter(&mut command, &workspace) {
            Ok(output) => {
                found_executable = true;
                output
            }
            Err(DocumentImportError::ConverterStart(error))
                if error.kind() == io::ErrorKind::NotFound =>
            {
                continue
            }
            Err(error) => return Err(error),
        };

        if !output.status.success() {
            let stderr = String::from_utf8_lossy(&output.stderr).trim().to_owned();
            let stdout = String::from_utf8_lossy(&output.stdout).trim().to_owned();
            let detail = if stderr.is_empty() { stdout } else { stderr };
            return Err(DocumentImportError::ConversionFailed(
                if detail.is_empty() {
                    format!("process exited with {}", output.status)
                } else {
                    detail
                },
            ));
        }
        break;
    }

    if !found_executable {
        return Err(DocumentImportError::LibreOfficeUnavailable);
    }

    let entries = fs::read_dir(&output_dir).map_err(DocumentImportError::Read)?;
    for entry in entries {
        let output_path = entry.map_err(DocumentImportError::Read)?.path();
        if output_path
            .extension()
            .is_some_and(|extension| extension.eq_ignore_ascii_case("pdf"))
        {
            return fs::read(output_path).map_err(DocumentImportError::Read);
        }
    }

    Err(DocumentImportError::OutputMissing)
}

fn libreoffice_candidates(resource_dir: Option<&Path>) -> Vec<PathBuf> {
    let mut candidates = Vec::new();
    if let Some(resources) = resource_dir {
        #[cfg(target_os = "macos")]
        candidates.push(
            resources
                .join("document-converter")
                .join("LibreOffice.app")
                .join("Contents")
                .join("MacOS")
                .join("soffice"),
        );

        #[cfg(target_os = "windows")]
        candidates.push(
            resources
                .join("document-converter")
                .join("LibreOffice")
                .join("program")
                .join("soffice.com"),
        );

        #[cfg(target_os = "linux")]
        candidates.push(
            resources
                .join("document-converter")
                .join("libreoffice")
                .join("program")
                .join("soffice"),
        );
    }

    if let Some(configured) = env::var_os("LIBREOFFICE_PATH").filter(|path| !path.is_empty()) {
        candidates.push(PathBuf::from(configured));
    }

    #[cfg(target_os = "macos")]
    candidates.push(PathBuf::from(
        "/Applications/LibreOffice.app/Contents/MacOS/soffice",
    ));

    #[cfg(target_os = "windows")]
    {
        for variable in ["PROGRAMFILES", "PROGRAMFILES(X86)"] {
            if let Some(directory) = env::var_os(variable) {
                candidates.push(
                    PathBuf::from(directory)
                        .join("LibreOffice")
                        .join("program")
                        .join("soffice.com"),
                );
            }
        }
    }

    candidates.push(PathBuf::from("libreoffice"));
    candidates.push(PathBuf::from("soffice"));
    candidates
}

fn file_url(path: &Path) -> String {
    let escaped = path
        .to_string_lossy()
        .replace('%', "%25")
        .replace(' ', "%20")
        .replace('#', "%23")
        .replace('?', "%3F")
        .replace('\\', "/");
    if escaped.starts_with('/') {
        format!("file://{escaped}")
    } else {
        format!("file:///{escaped}")
    }
}

#[cfg(any(target_os = "windows", test))]
fn microsoft_office_application(extension: &str) -> Option<&'static str> {
    match extension {
        "doc" | "docx" | "docm" | "dot" | "dotx" | "odt" | "rtf" => Some("Word.Application"),
        "ppt" | "pptx" | "pps" | "ppsx" | "pot" | "potx" | "odp" => Some("PowerPoint.Application"),
        "xls" | "xlsx" | "xlsm" | "ods" => Some("Excel.Application"),
        _ => None,
    }
}

/// Converts one file to PDF through Office automation with macros disabled.
#[cfg(any(target_os = "windows", test))]
const OFFICE_CONVERSION_SCRIPT: &str = r#"
param([string]$Application, [string]$InputPath, [string]$OutputPath)
$ErrorActionPreference = 'Stop'
$app = $null
$document = $null
try {
  $app = New-Object -ComObject $Application
  $app.Visible = $false
  # Programmatic opens enable macros by default. Force-disable them and
  # confirm the setting took effect before any file is opened.
  $app.AutomationSecurity = 3
  if ($app.AutomationSecurity -ne 3) {
    throw "Could not disable macros in $Application."
  }
  switch ($Application) {
    'Word.Application' {
      $app.DisplayAlerts = 0
      $document = $app.Documents.Open($InputPath, $false, $true)
      $document.ExportAsFixedFormat($OutputPath, 17)
    }
    'PowerPoint.Application' {
      $document = $app.Presentations.Open($InputPath, $true, $true, $false)
      $document.SaveAs($OutputPath, 32)
    }
    'Excel.Application' {
      $app.DisplayAlerts = $false
      $app.EnableEvents = $false
      $document = $app.Workbooks.Open($InputPath, 0, $true)
      $document.ExportAsFixedFormat(0, $OutputPath)
    }
    default { throw "Unsupported Microsoft Office application: $Application" }
  }
} finally {
  if ($null -ne $document) {
    if ($Application -eq 'Word.Application') { $document.Close(0) }
    elseif ($Application -eq 'PowerPoint.Application') { $document.Close() }
    else { $document.Close($false) }
  }
  if ($null -ne $app) { $app.Quit() }
  [GC]::Collect()
  [GC]::WaitForPendingFinalizers()
}
"#;

#[cfg(target_os = "windows")]
fn convert_with_microsoft_office(
    path: &Path,
    extension: &str,
) -> Result<Vec<u8>, DocumentImportError> {
    let application =
        microsoft_office_application(extension).ok_or(DocumentImportError::Unsupported)?;
    let workspace = ConversionWorkspace::create()?;
    let output_path = workspace.output_dir().join("converted.pdf");
    let script_path = workspace.root.join("convert.ps1");
    let script = OFFICE_CONVERSION_SCRIPT;
    fs::write(&script_path, script).map_err(DocumentImportError::Workspace)?;

    let mut command = Command::new("powershell.exe");
    command
        .arg("-NoLogo")
        .arg("-NoProfile")
        .arg("-NonInteractive")
        .arg("-ExecutionPolicy")
        .arg("Bypass")
        .arg("-File")
        .arg(&script_path)
        .arg("-Application")
        .arg(application)
        .arg("-InputPath")
        .arg(path)
        .arg("-OutputPath")
        .arg(&output_path);
    let output = run_converter(&mut command, &workspace)?;

    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr).trim().to_owned();
        let stdout = String::from_utf8_lossy(&output.stdout).trim().to_owned();
        let detail = if stderr.is_empty() { stdout } else { stderr };
        return Err(DocumentImportError::MicrosoftOfficeConversionFailed(
            if detail.is_empty() {
                format!("process exited with {}", output.status)
            } else {
                detail
            },
        ));
    }

    fs::read(output_path).map_err(DocumentImportError::Read)
}

#[cfg(test)]
mod tests {
    use super::{
        libreoffice_candidates, microsoft_office_application, prepare_document,
        validate_office_format, OFFICE_CONVERSION_SCRIPT,
    };

    #[test]
    fn office_fallback_disables_macros_before_opening() {
        let script = OFFICE_CONVERSION_SCRIPT;
        let disable = script
            .find("$app.AutomationSecurity = 3")
            .expect("script disables macros");
        let check = script
            .find("$app.AutomationSecurity -ne 3")
            .expect("script checks the setting");
        for open in [
            ".Documents.Open(",
            ".Presentations.Open(",
            ".Workbooks.Open(",
        ] {
            let index = script.find(open).expect("script opens the file");
            assert!(disable < check && check < index);
        }
    }
    use std::fs;
    use std::path::{Path, PathBuf};

    #[cfg(unix)]
    #[test]
    fn conversion_timeout_kills_and_reaps_the_child() {
        use super::{wait_for_conversion, DocumentImportError};
        use std::os::unix::process::CommandExt;
        use std::process::{Command, Stdio};
        use std::time::Duration;

        let child = Command::new("sleep")
            .arg("2")
            .process_group(0)
            .spawn()
            .expect("start sleeping converter");

        let pid = child.id().to_string();
        let timeout = Duration::from_millis(20);
        let result = wait_for_conversion(child, timeout);

        assert!(
            matches!(result, Err(DocumentImportError::ConversionTimedOut(duration)) if duration == timeout)
        );
        let process_exists = Command::new("/bin/kill")
            .args(["-0", &pid])
            .stderr(Stdio::null())
            .status()
            .expect("check converter process")
            .success();
        assert!(!process_exists, "converter process was not reaped");
    }

    #[test]
    fn bundled_converter_is_the_first_candidate() {
        let resources = Path::new("/fellowshow/resources");
        let candidates = libreoffice_candidates(Some(resources));

        #[cfg(target_os = "macos")]
        let expected = PathBuf::from(
            "/fellowshow/resources/document-converter/LibreOffice.app/Contents/MacOS/soffice",
        );
        #[cfg(target_os = "windows")]
        let expected = PathBuf::from(
            "/fellowshow/resources/document-converter/LibreOffice/program/soffice.com",
        );
        #[cfg(target_os = "linux")]
        let expected =
            PathBuf::from("/fellowshow/resources/document-converter/libreoffice/program/soffice");

        assert_eq!(candidates.first(), Some(&expected));
    }

    #[test]
    fn windows_office_formats_map_to_their_native_converter() {
        assert_eq!(
            microsoft_office_application("docx"),
            Some("Word.Application")
        );
        assert_eq!(
            microsoft_office_application("pptx"),
            Some("PowerPoint.Application")
        );
        assert_eq!(
            microsoft_office_application("xlsx"),
            Some("Excel.Application")
        );
        assert_eq!(microsoft_office_application("pdf"), None);
    }

    #[test]
    fn pdf_documents_are_returned_without_conversion() {
        let path =
            std::env::temp_dir().join(format!("fellowshow-pdf-test-{}.pdf", std::process::id()));
        let bytes = b"%PDF-1.4\n%%EOF\n";
        fs::write(&path, bytes).expect("write PDF fixture");

        let result = prepare_document(&path, None).expect("read PDF");
        let _ = fs::remove_file(&path);

        assert_eq!(result, bytes);
    }

    #[test]
    fn modern_office_formats_reject_plain_text_before_conversion() {
        let directory = tempfile::tempdir().expect("create fixture directory");
        let path = directory.path().join("broken.docx");
        fs::write(&path, b"This is not an Office document").expect("write fixture");
        for extension in [
            "docx", "docm", "dotx", "pptx", "ppsx", "potx", "xlsx", "xlsm", "odt", "odp", "ods",
        ] {
            let result = validate_office_format(&path, extension);
            assert!(result.is_err(), "accepted plain text for {extension}");
        }
    }

    #[test]
    fn truncated_office_headers_return_a_format_error() {
        let directory = tempfile::tempdir().expect("create fixture directory");
        let path = directory.path().join("broken.pptx");
        fs::write(&path, b"PK").expect("write fixture");
        let error = validate_office_format(&path, "pptx").expect_err("reject truncated header");
        assert!(error.to_string().contains("contents do not match"));
    }

    #[test]
    #[ignore = "requires LibreOffice and FELLOWSHOW_DOCUMENT_TEST_DIR fixtures"]
    fn libreoffice_fixtures_convert_to_pdf() {
        let fixture_dir = std::env::var_os("FELLOWSHOW_DOCUMENT_TEST_DIR")
            .map(PathBuf::from)
            .expect("set FELLOWSHOW_DOCUMENT_TEST_DIR");
        let resource_dir = std::env::var_os("FELLOWSHOW_DOCUMENT_RESOURCE_DIR").map(PathBuf::from);
        let converted_dir = fixture_dir.join("converted");
        fs::create_dir_all(&converted_dir).expect("create converted fixture directory");
        for name in ["e2e-two-pages.docx", "e2e-two-slides.pptx"] {
            let pdf = prepare_document(&fixture_dir.join(name), resource_dir.as_deref())
                .unwrap_or_else(|error| panic!("convert {name}: {error}"));
            assert!(pdf.starts_with(b"%PDF-"), "{name} did not produce a PDF");
            fs::write(converted_dir.join(format!("{name}.pdf")), pdf)
                .expect("save converted fixture for visual inspection");
        }
    }

    #[test]
    #[ignore = "requires LibreOffice and FELLOWSHOW_DOCUMENT_TEST_DIR fixtures"]
    fn corrupted_office_fixtures_return_errors() {
        let fixture_dir = std::env::var_os("FELLOWSHOW_DOCUMENT_TEST_DIR")
            .map(PathBuf::from)
            .expect("set FELLOWSHOW_DOCUMENT_TEST_DIR");
        let resource_dir = std::env::var_os("FELLOWSHOW_DOCUMENT_RESOURCE_DIR").map(PathBuf::from);
        for name in ["e2e-corrupted.docx", "e2e-corrupted.pptx"] {
            assert!(
                prepare_document(&fixture_dir.join(name), resource_dir.as_deref()).is_err(),
                "{name} was accepted"
            );
        }
    }

    #[cfg(target_os = "windows")]
    #[test]
    #[ignore = "requires Microsoft Office and FELLOWSHOW_DOCUMENT_TEST_DIR fixtures"]
    fn microsoft_office_fixtures_convert_to_pdf() {
        let fixture_dir = std::env::var_os("FELLOWSHOW_DOCUMENT_TEST_DIR")
            .map(PathBuf::from)
            .expect("set FELLOWSHOW_DOCUMENT_TEST_DIR");
        let resource_dir = std::env::var_os("FELLOWSHOW_DOCUMENT_RESOURCE_DIR").map(PathBuf::from);
        for name in ["sample.docx", "sample.pptx", "sample.xlsx"] {
            let pdf = prepare_document(&fixture_dir.join(name), resource_dir.as_deref())
                .unwrap_or_else(|error| panic!("convert {name}: {error}"));
            assert!(pdf.starts_with(b"%PDF-"), "{name} did not produce a PDF");
        }
    }
}
