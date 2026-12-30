#!/usr/bin/env bash
# The certificate authority of Deceneo, and the requests to it. One file, copied
# to every machine that needs it: the authority runs `init` and `sign`, the
# gateway and the nodes run `request`. docs/security.md says when.
#
#   deceneo-ca.sh init DIR                        make the authority, once
#   deceneo-ca.sh request KEY REQUEST             make a private key and a request
#   deceneo-ca.sh sign DIR ROLE REQUEST CERTIFICATE NAME...
#                                                 sign a request
#   deceneo-ca.sh list DIR                        what was signed, and until when
#
# ROLE and its names:
#   gateway      names and addresses the clients and the agents reach it by
#   node         one name, the id of the node; it is what the gateway knows it by
#   llama-swap   names and addresses llama-swap is reached by; add 127.0.0.1, for
#                the agent beside it
#   dashboard    names and addresses the browsers open the dashboard by
#
# A private key never leaves the machine it is made on: a request holds only the
# public half. The names are those given to `sign`, never what a request asks for.
# No file that is there already is ever overwritten.
set -euo pipefail
umask 077

ca_days=3650
days=730

die() {
    echo "error: $*" >&2
    exit 1
}

usage() {
    sed --quiet '2,/^set /{/^set /d;s/^# \{0,1\}//;p}' "${BASH_SOURCE[0]}" >&2
    exit 2
}

# What is being written, removed if it is not finished.
partial=()
trap 'rm -rf -- "${partial[@]}"' EXIT

# Gives the finished file its name, unless the name is taken: then the file that
# is there may be in use. The contents go to the disk first: otherwise a power cut
# just after leaves an empty file with the right name.
finish() {
    sync -- "$1"
    if ! ln -- "$1" "$2" 2>/dev/null; then
        absent "$2"
        # A file system without links, like that of most USB sticks.
        mv --no-clobber -- "$1" "$2"
    fi
    rm -f -- "$1"
}

absent() {
    local file
    for file; do
        if [[ -e $file || -L $file ]]; then
            die "$file is already there, and it was left as it is"
        fi
    done
}

# Asks for the passphrase and leaves it in `passphrase`. It goes to openssl
# through a pipe: among the arguments every user would see it.
passphrase=
ask() {
    IFS= read -rsp "$1: " passphrase || die "no passphrase"
    echo >&2
}

init() {
    (($# == 1)) || usage
    local dir=${1%/} first
    absent "$dir"
    echo "Choose the passphrase of the authority, at least 12 characters, and write it" >&2
    echo "down: without it nothing can be signed any more, and nobody can recover it." >&2
    ask "Passphrase"
    ((${#passphrase} >= 12)) || die "it is shorter than 12 characters"
    first=$passphrase
    ask "Once more"
    [[ $passphrase == "$first" ]] || die "they are not the same"
    # All or nothing: the directory gets its name when everything is in it.
    mkdir -- "$dir.new"
    partial=("$dir.new")
    mkdir -- "$dir.new/signed"
    openssl genpkey -algorithm EC -pkeyopt ec_paramgen_curve:P-256 -aes-256-cbc \
        -pass fd:3 -out "$dir.new/ca.key" 3< <(printf %s "$passphrase")
    openssl req -new -x509 -key "$dir.new/ca.key" -passin fd:3 -days "$ca_days" -sha256 \
        -config <(printf '%s\n' '[req]' 'distinguished_name=dn' 'x509_extensions=ext' \
            'prompt=no' '[dn]' 'CN=Deceneo CA' '[ext]' \
            'basicConstraints=critical,CA:TRUE,pathlen:0' \
            'keyUsage=critical,keyCertSign,cRLSign' 'subjectKeyIdentifier=hash') \
        -out "$dir.new/ca.crt" 3< <(printf %s "$passphrase")
    chmod 644 -- "$dir.new/ca.crt"
    sync -- "$dir.new/ca.key" "$dir.new/ca.crt"
    absent "$dir"
    mv --no-target-directory -- "$dir.new" "$dir"
    echo "Made $dir/ca.key, which stays here, and $dir/ca.crt, for every machine."
    echo "The authority expires on $(expiry "$dir/ca.crt")."
}

request() {
    (($# == 2)) || usage
    local key=$1 request=$2
    absent "$request"
    partial=("$key.new" "$request.new")
    if [[ -e $key ]]; then
        echo "Using the key that is there already: $key" >&2
    else
        openssl genpkey -algorithm EC -pkeyopt ec_paramgen_curve:P-256 \
            -out "$key.new"
        finish "$key.new" "$key"
    fi
    # The name is a placeholder: the authority writes its own.
    openssl req -new -key "$key" -sha256 \
        -config <(printf '%s\n' '[req]' 'distinguished_name=dn' 'prompt=no' '[dn]' \
            'CN=request') -out "$request.new"
    chmod 644 -- "$request.new"
    finish "$request.new" "$request"
    echo "Made $request, to be signed. The key stays here: $key"
}

# Eight groups of up to four digits, or fewer with one `::` in the place of those
# that are missing.
is_ipv6() {
    local group groups=() count=0
    [[ $1 =~ ^[0-9a-f:]+$ && $1 != *:::* && $1 != *::*::* ]] || return 1
    [[ $1 == ::* || $1 != :* ]] && [[ $1 == *:: || $1 != *: ]] || return 1
    IFS=: read -ra groups <<<"$1"
    for group in "${groups[@]}"; do
        ((${#group} <= 4)) || return 1
        [[ -z $group ]] || count=$((count + 1))
    done
    if [[ $1 == *::* ]]; then ((count < 8)); else ((count == 8)); fi
}

# `DNS:name` or `IP:address`, checked. What openssl reads as a list or as another
# kind of name must not get through.
alternative_name() {
    local label='[a-z0-9]([a-z0-9-]{0,61}[a-z0-9])?'
    local part='(25[0-5]|2[0-4][0-9]|1[0-9][0-9]|[1-9]?[0-9])'
    if [[ $1 =~ ^$part\.$part\.$part\.$part$ ]] || is_ipv6 "$1"; then
        echo "IP:$1"
    elif [[ $1 =~ ^[0-9.]+$ || $1 == *:* ]]; then
        die "$1 is not an address"
    elif [[ $1 =~ ^$label(\.$label)*$ && ${#1} -le 253 ]]; then
        echo "DNS:$1"
    else
        die "$1 is neither a name in lower case nor an address"
    fi
}

sign() {
    (($# >= 5)) || usage
    local dir=$1 role=$2 request=$3 certificate=$4
    shift 4
    [[ -f $dir/ca.key && -f $dir/ca.crt ]] || die "there is no authority in $dir: run init"
    local usage_of_key name names=()
    case $role in
        gateway | llama-swap | dashboard) usage_of_key=serverAuth ;;
        node)
            usage_of_key=clientAuth
            (($# == 1)) || die "a node has exactly one name, its id"
            [[ $1 =~ ^[a-z]([a-z0-9-]{0,30}[a-z0-9])?$ ]] ||
                die "$1 is not the id of a node: a letter, then up to 31 lower case letters, digits and -"
            ;;
        *) die "$role is not a role: gateway, node, llama-swap or dashboard" ;;
    esac
    for name; do
        name="$(alternative_name "$name")"
        names+=("$name")
    done
    absent "$certificate"
    # The key in the request, and whether whoever made it has that key.
    # In words, because some versions of openssl end with 0 all the same.
    [[ $(openssl req -in "$request" -noout -verify 2>&1) == *"verify OK"* ]] ||
        die "$request is not a request, or it is damaged"
    openssl req -in "$request" -noout -text | grep --quiet 'ASN1 OID: prime256v1' ||
        die "the key in $request is not of the expected kind (EC P-256)"
    openssl x509 -in "$dir/ca.crt" -noout -checkend $((days * 86400)) >/dev/null ||
        die "the authority itself expires in less than $days days: make another one"

    local serial said
    serial="$(openssl rand -hex 16)"
    ask "Passphrase of the authority"
    openssl pkey -in "$dir/ca.key" -passin fd:3 -noout 3< <(printf %s "$passphrase") 2>/dev/null ||
        die "that is not the passphrase of $dir/ca.key"
    partial=("$certificate.new")
    # The subject and the extensions of the request are not copied.
    said="$(openssl x509 -req -in "$request" -CA "$dir/ca.crt" -CAkey "$dir/ca.key" \
        -passin fd:3 -set_serial "0x$serial" -days "$days" -sha256 -subj "/CN=${1:0:64}" \
        -extfile <(printf '%s\n' 'basicConstraints=critical,CA:FALSE' \
            'keyUsage=critical,digitalSignature' "extendedKeyUsage=$usage_of_key" \
            'subjectKeyIdentifier=hash' 'authorityKeyIdentifier=keyid' \
            "subjectAltName=$(IFS=, && echo "${names[*]}")") \
        -out "$certificate.new" 3< <(printf %s "$passphrase") 2>&1)" ||
        die "openssl does not sign it: $said"
    openssl verify -CAfile "$dir/ca.crt" "$certificate.new" >/dev/null ||
        die "the certificate does not verify"
    chmod 644 -- "$certificate.new"
    # Kept, to know what is around and when it expires.
    cp -- "$certificate.new" "$dir/signed/$(date +%Y%m%d)-$role-$1-${serial:0:8}.crt"
    finish "$certificate.new" "$certificate"
    echo "Signed $certificate, $role: ${names[*]}"
    echo "Write down when it has to be renewed: $(expiry "$certificate")"
}

expiry() {
    date --date "$(openssl x509 -in "$1" -noout -enddate | cut --delimiter== --fields=2)" +%Y-%m-%d
}

list() {
    (($# == 1)) || usage
    [[ -f $1/ca.crt ]] || die "there is no authority in $1"
    echo "$(expiry "$1/ca.crt")  the authority itself"
    local certificate
    for certificate in "$1"/signed/*.crt; do
        [[ -e $certificate ]] || continue
        echo "$(expiry "$certificate")  ${certificate##*/}"
    done | sort
}

command -v openssl >/dev/null || die "openssl is not installed"
command=${1-}
(($# == 0)) || shift
case $command in
    init) init "$@" ;;
    request) request "$@" ;;
    sign) sign "$@" ;;
    list) list "$@" ;;
    *) usage ;;
esac
