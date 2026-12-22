#!/usr/bin/env bash
# The task board service of a Buzz server, as a system service running as
# its own user, buzz-board, which owns every board. Installs it, and run
# again updates it: buzz-server (sumit-m/buzz-agents server/vps) runs it
# after unpacking a release.
#
#   sudo server/deploy/install.sh
#
#   /opt/buzz-board/buzz-board-service   the service
#   /opt/buzz-agents/bin/buzz-board      the command agents use a board with
#   /etc/buzz-board/env                  the communities and settings (README)
#   /var/lib/buzz-board/boards           the boards
#   /var/lib/buzz-board/before-update    the boards as they were before the
#                                        last new build ran: an engine update
#                                        may change their format for good
#   /run/buzz-board/board.sock           its socket, for Caddy
#
# Admins are ADMIN_GROUP (default buzz-agents-admin, from buzz-agents): they
# edit /etc/buzz-board/env and may restart the service.
#   BUZZ_RELAY_URLS   the communities' origins, for a new env file
#   BUILT             the folder of the built binaries (default
#                     server/target/release)
set -euo pipefail
[[ $EUID == 0 ]] || { echo "install: needs sudo" >&2; exit 1; }
here="$(cd "$(dirname "$0")" && pwd)"
built="${BUILT:-$here/../target/release}"
group="${ADMIN_GROUP:-buzz-agents-admin}"
lib=/opt/buzz-board
config=/etc/buzz-board
data=/var/lib/buzz-board
agents_bin=/opt/buzz-agents/bin

getent group "$group" >/dev/null || { echo "install: no group $group (set up buzz-agents first)" >&2; exit 1; }
for binary in buzz-board buzz-board-service; do
  [[ -f "$built/$binary" ]] || { echo "install: no $built/$binary (cargo build --release in server/)" >&2; exit 1; }
done
[[ -f "$config/env" || -n "${BUZZ_RELAY_URLS:-}" ]] || { echo "install: set BUZZ_RELAY_URLS" >&2; exit 1; }

getent passwd buzz-board >/dev/null ||
  useradd --system --user-group --no-create-home --home-dir /nonexistent --shell /usr/sbin/nologin buzz-board
install -d -m 755 "$lib" "$data"
install -d -o root -g "$group" -m 2775 "$config"
# The boards are their owners' alone: no admin group on them.
install -d -o buzz-board -g buzz-board -m 700 "$data/boards"

if [[ ! -f "$config/env" ]]; then
  {
    echo "# Each community's public origin on this server, comma-separated."
    echo "BUZZ_RELAY_URLS=$BUZZ_RELAY_URLS"
    echo "# CA bundle for a relay on Caddy's local authority (tls internal); remove on a public certificate."
    [[ ! -f /etc/buzz-agents/ca-bundle.pem ]] || echo "BUZZ_BOARD_CA=/etc/buzz-agents/ca-bundle.pem"
    echo "# How long an owner's message lets an agent use their board."
    echo "# BUZZ_BOARD_ASK_MINUTES=60"
  } >"$config/env"
  chown "root:$group" "$config/env"
  chmod 664 "$config/env"
fi

install -m 644 "$here/buzz-board.socket" "$here/buzz-board.service" /etc/systemd/system/
cat >/etc/polkit-1/rules.d/50-buzz-board.rules <<EOF
// Written by buzz-board server/deploy/install.sh: admins restart the board service.
polkit.addRule(function (action, subject) {
  if (action.id != "org.freedesktop.systemd1.manage-units") return;
  var unit = action.lookup("unit") || "";
  var verb = action.lookup("verb") || "";
  if ((unit == "buzz-board.service" || unit == "buzz-board.socket") &&
      ["start", "stop", "restart", "try-restart"].indexOf(verb) >= 0 &&
      subject.isInGroup("$group")) {
    return polkit.Result.YES;
  }
});
EOF
systemctl daemon-reload

# Replaced by rename, so whatever runs the old file keeps it.
put() {
  install -m 755 "$1" "$2.new"
  mv -f "$2.new" "$2"
}
if ! cmp -s "$built/buzz-board-service" "$lib/buzz-board-service"; then
  # The socket too: a request would start the old build again meanwhile.
  systemctl stop buzz-board.socket buzz-board.service 2>/dev/null || true
  if [[ -n "$(find "$data/boards" -type f -print -quit)" ]]; then
    rm -rf "$data/before-update.new"
    cp -a "$data/boards" "$data/before-update.new"
    rm -rf "$data/before-update"
    mv "$data/before-update.new" "$data/before-update"
  fi
  put "$built/buzz-board-service" "$lib/buzz-board-service"
fi
if [[ -d "$agents_bin" ]] && ! cmp -s "$built/buzz-board" "$agents_bin/buzz-board"; then
  put "$built/buzz-board" "$agents_bin/buzz-board"
fi
systemctl enable --now buzz-board.socket
# A unit that changed applies to the next start.
systemctl try-restart buzz-board.service
echo "board: socket /run/buzz-board/board.sock, env $config/env"
