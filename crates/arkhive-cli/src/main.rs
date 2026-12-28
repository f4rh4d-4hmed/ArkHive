mod cmd;

const USAGE: &str = "\
arkhive-cli: browse and extract remote archives without downloading them

USAGE
  arkhive-cli verify  <url>                         check that the server honours Range requests
  arkhive-cli list    <url> [--json]                list the files in an archive
  arkhive-cli index   <url> [--json] [-o out.json]  write the full index
  arkhive-cli extract <url> --file <entry>... [-o dir]

<url> is a link, a quoted cURL command, or a path to a local archive.

OPTIONS
  --timeout <secs>      per-request timeout (default 90)
  --output-dir <dir>    same as -o for extract (default: current directory)
  --user-agent <ua>     User-Agent to send
  --header 'Name: v'    extra request header (repeatable)

EXIT CODES
  0 success            1 usage error          2 server has no usable Range support
  3 indexing failed    4 extraction failed    5 network error";

#[tokio::main]
async fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    std::process::exit(cmd::run(&args, USAGE).await);
}
