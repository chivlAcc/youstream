import argparse
import shutil
import subprocess
import sys
from datetime import datetime
from pathlib import Path
from urllib.parse import urljoin

GITHUB_BASE = "https://github.com/"


def run_cmd(cmd: list[str], cwd: Path, check: bool = True) -> subprocess.CompletedProcess:
    """Run a shell command and return the completed process."""
    result = subprocess.run(cmd, cwd=cwd, text=True, capture_output=True)
    if check and result.returncode != 0:
        print(f"\n[ERROR] Command failed: {' '.join(cmd)}")
        if result.stderr:
            print(result.stderr.strip())
        sys.exit(result.returncode)
    return result


def get_gh_username(cwd: Path) -> str | None:
    """Fetch the currently authenticated GitHub username via gh CLI."""
    if not shutil.which("gh"):
        return None
    res = run_cmd(["gh", "api", "user", "-q", ".login"], cwd=cwd, check=False)
    return res.stdout.strip() if res.returncode == 0 else None


def normalize_repo_input(raw_input: str, default_owner: str | None) -> tuple[str, str]:
    """
    Convert user input ('repo-name', 'user/repo-name', or full HTTPS URL)
    into ('owner/repo', 'https://github.com').
    """
    cleaned = raw_input.strip().rstrip("/")
    if cleaned.endswith(".git"):
        cleaned = cleaned[:-4]

    # Strip any domain prefix (handles both valid and previously malformed URLs)
    for prefix in ("https://github.com/", "http://github.com", "https://github.com", "http://github.com"):
        if cleaned.startswith(prefix):
            cleaned = cleaned[len(prefix):]
            break

    cleaned = cleaned.strip("/")

    if "/" in cleaned:
        slug = cleaned
    else:
        if not default_owner:
            print("[ERROR] Could not detect your GitHub username automatically.")
            print("Please enter the repository as 'username/repo-name' or a full GitHub URL.")
            sys.exit(1)
        slug = f"{default_owner}/{cleaned}"

    url = urljoin(GITHUB_BASE, f"{slug}.git")
    return slug, url


def ensure_repo_exists_on_github(slug: str, visibility: str | None, cwd: Path):
    """Check if the repo exists on GitHub; if not, offer to create it via gh CLI."""
    if not shutil.which("gh"):
        print("\n[INFO] GitHub CLI ('gh') not found. Skipping automatic existence check.")
        print(f"Make sure '{slug}' already exists on GitHub before pushing.")
        return

    check_res = run_cmd(["gh", "repo", "view", slug], cwd=cwd, check=False)
    if check_res.returncode == 0:
        print(f"[OK] Found existing GitHub repository: {slug}")
        return

    print(f"\n[!] Repository '{slug}' was NOT found on GitHub (or is private/inaccessible).")
    if visibility:
        choice = "y"
    else:
        choice = input(f"Do you want to create '{slug}' on GitHub right now? (y/n): ").strip().lower()

    if choice != "y":
        print("Aborted. Create the repository on GitHub first or choose another name.")
        sys.exit(1)

    if not visibility:
        vis_input = input("Visibility — [1] Public or [2] Private (default: 1): ").strip()
        visibility = "private" if vis_input == "2" else "public"

    print(f"Creating {visibility} repository '{slug}' on GitHub...")
    run_cmd(["gh", "repo", "create", slug, f"--{visibility}"], cwd=cwd)
    print(f"[OK] Created repository: {urljoin(GITHUB_BASE, slug)}")


def main():
    parser = argparse.ArgumentParser(description="Dynamically mirror a local folder 100% to a GitHub repo.")
    parser.add_argument("--repo", help="Target repo ('repo-name', 'user/repo-name', or full URL)")
    parser.add_argument("--public", action="store_true", help="Create as public if repo does not exist")
    parser.add_argument("--private", action="store_true", help="Create as private if repo does not exist")
    parser.add_argument("--dir", help="Folder to sync (defaults to the folder containing this script)")
    args = parser.parse_args()

    repo_dir = Path(args.dir).resolve() if args.dir else Path(__file__).resolve().parent
    if not repo_dir.is_dir():
        print(f"[ERROR] Folder does not exist: {repo_dir}")
        sys.exit(1)

    print(f"Target local folder: {repo_dir}")

    # 1. Initialize Git if needed
    if not (repo_dir / ".git").exists():
        print("No .git folder found. Initializing new Git repository...")
        run_cmd(["git", "init", "-b", "main"], cwd=repo_dir)

    # 2. Check existing remote URL & auto-repair if malformed
    remote_res = run_cmd(["git", "remote", "get-url", "origin"], cwd=repo_dir, check=False)
    current_remote = remote_res.stdout.strip() if remote_res.returncode == 0 else None

    if current_remote:
        if current_remote.rstrip("/") in ("https://github.com", "http://github.com"):
            current_remote = None
        elif current_remote.startswith("https://github.com") and not current_remote.startswith(GITHUB_BASE):
            fixed_slug = current_remote[len("https://github.com"):].strip("/")
            current_remote = urljoin(GITHUB_BASE, fixed_slug)
            run_cmd(["git", "remote", "set-url", "origin", current_remote], cwd=repo_dir)
            print(f"[FIXED] Repaired malformed URL -> {current_remote}")

    gh_user = get_gh_username(repo_dir)
    target_input = args.repo

    # 3. Determine which repository to use
    if not target_input:
        if current_remote:
            print(f"\nCurrently linked repo: {current_remote}")
            switch = input("Press ENTER to sync to this repo, or type a different repo name/URL: ").strip()
            target_input = switch if switch else current_remote
        else:
            prompt_hint = f"(e.g. 'my-repo' or '{gh_user}/my-repo')" if gh_user else "(e.g. 'username/my-repo' or full URL)"
            target_input = input(f"\nEnter target GitHub repo {prompt_hint}: ").strip()
            if not target_input:
                print("[ERROR] No repository provided.")
                sys.exit(1)

    slug, target_url = normalize_repo_input(target_input, gh_user)

    # 4. Verify if repo exists on GitHub (and create it if missing)
    vis_flag = "private" if args.private else ("public" if args.public else None)
    ensure_repo_exists_on_github(slug, vis_flag, repo_dir)

    # 5. Set or update 'origin' remote
    if current_remote is None:
        run_cmd(["git", "remote", "remove", "origin"], cwd=repo_dir, check=False)
        run_cmd(["git", "remote", "add", "origin", target_url], cwd=repo_dir)
        print(f"Linked origin -> {target_url}")
    elif current_remote != target_url:
        run_cmd(["git", "remote", "set-url", "origin", target_url], cwd=repo_dir)
        print(f"Updated origin -> {target_url}")

    # 6. Detect current branch safely (handles brand-new repos with 0 commits)
    branch_res = run_cmd(["git", "rev-parse", "--abbrev-ref", "HEAD"], cwd=repo_dir, check=False)
    if branch_res.returncode == 0 and branch_res.stdout.strip() not in ("", "HEAD"):
        branch = branch_res.stdout.strip()
    else:
        sym_res = run_cmd(["git", "symbolic-ref", "--short", "HEAD"], cwd=repo_dir, check=False)
        branch = sym_res.stdout.strip() if sym_res.returncode == 0 and sym_res.stdout.strip() else "main"

    # 7. Stage ALL local changes (additions, modifications, renames, deletions)
    run_cmd(["git", "add", "-A"], cwd=repo_dir)

    # 8. Commit if changes exist
    status_res = run_cmd(["git", "status", "--porcelain"], cwd=repo_dir)
    changes = status_res.stdout.strip()

    if changes:
        print("\nChanges detected:")
        print(changes)
        timestamp = datetime.now().strftime("%Y-%m-%d %H:%M:%S")
        commit_msg = f"Sync files ({timestamp})"
        run_cmd(["git", "commit", "-m", commit_msg], cwd=repo_dir)
        print(f"\nCommitted: {commit_msg}")
    else:
        print("\nNo local file changes detected. Verifying remote mirror...")

    # 9. Force push so GitHub matches local 100%
    print(f"Syncing to {slug} ({branch})...")
    run_cmd(["git", "push", "--force", "-u", "origin", branch], cwd=repo_dir)

    print(f"\n[SUCCESS] {urljoin(GITHUB_BASE, slug)} now matches your local folder 100%.")


if __name__ == "__main__":
    main()
