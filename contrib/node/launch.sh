#!/bin/sh
# launch.sh: the EC2 instance of a node, from a values file. POSIX sh; runs where the node's owner
# has the AWS CLI and jq. Nothing here runs on the node, and provision.sh never calls AWS.
#
# The values file (KEY=value lines, keys below and in README.md) names everything about the
# instance: type, image, network, CPU options, tenancy, root volume, metadata options, shutdown
# behaviour, termination protection, instance profile and tags. It lives outside this repository,
# with the node's other private files.
#
#   launch.sh plan VALUES    prints the `aws ec2 run-instances` command of the values, the
#                            account, the client token and the line `plan sha256 <hex>`, the
#                            SHA-256 of the account and that command line; calls nothing
#   launch.sh check VALUES   reads the account: the instance tagged Name=TAG_NAME (not
#                            terminated), one `drift: launch: <what>` line per difference, then
#                            `<n> drift`; exit 0 with 0 drift, 1 otherwise
#   launch.sh apply VALUES   the one mode that changes AWS: it runs the command of plan with the
#                            plan's client token, and only when the file APPROVAL_FILE has a line
#                            that is the plan's SHA-256 and no instance has the tag; then checks.
#                            An instance that has the tag is never launched again, changed or
#                            ended here
#
# check and apply run only under an identity of ACCOUNT_ID (aws sts get-caller-identity). The
# approval file is written by the operator of the node's owner after the owner approved that
# plan, at a path outside every repository an agent can write; a plan that changed in any value
# has another SHA-256, and apply refuses it (exit 3). SHUTDOWN_BEHAVIOR=terminate needs NODE_CONF,
# the node's provision config, without IDLE_POWEROFF and MAX_UP: a poweroff of that node would
# end the instance and delete its root volume. AWS names another aws command (the tests use one).
set -u
AWS=${AWS:-aws}

usage() {
  sed -n '2,/^set -u$/p' "$0" | sed '$d' | sed 's/^# \{0,1\}//' >&2
  exit 2
}
fail() {
  echo "launch: $*" >&2
  exit 2
}

keys='ACCOUNT_ID REGION INSTANCE_TYPE AMI_ID SUBNET_ID SECURITY_GROUP_ID INSTANCE_PROFILE CPU_CORES THREADS_PER_CORE TENANCY ROOT_DEVICE ROOT_GB ROOT_TYPE SHUTDOWN_BEHAVIOR TERMINATION_PROTECTION TAG_NAME TAG_PURPOSE APPROVAL_FILE NODE_CONF'

# Reads the values file $1 into the variables of its keys and checks the form of each value.
read_values() {
  [ -r "$1" ] || fail "cannot read $1"
  for k in $keys; do eval "$k="; done
  ln=0
  while IFS= read -r line || [ -n "$line" ]; do
    ln=$((ln + 1))
    [ -n "$line" ] || continue
    case $line in [A-Z]*=*) ;; *) fail "$1:$ln: not KEY=value" ;; esac
    k=${line%%=*}
    case " $keys " in *" $k "*) ;; *) fail "$1:$ln: unknown key $k" ;; esac
    eval "$k=\${line#*=}"
  done <"$1"
  for k in ACCOUNT_ID REGION INSTANCE_TYPE AMI_ID SUBNET_ID SECURITY_GROUP_ID ROOT_GB TAG_NAME APPROVAL_FILE; do
    eval "v=\$$k"
    [ -n "$v" ] || fail "$1: required key $k is missing or empty"
  done
  TENANCY=${TENANCY:-default}
  ROOT_DEVICE=${ROOT_DEVICE:-/dev/xvda}
  ROOT_TYPE=${ROOT_TYPE:-gp3}
  SHUTDOWN_BEHAVIOR=${SHUTDOWN_BEHAVIOR:-stop}
  TERMINATION_PROTECTION=${TERMINATION_PROTECTION:-on}
  form REGION "$REGION" '[a-z][a-z]-[a-z]*-[0-9]' 'a region such as eu-central-1'
  form INSTANCE_TYPE "$INSTANCE_TYPE" '[a-z0-9]*.[a-z0-9]*' 'an instance type such as m7a.2xlarge'
  form AMI_ID "$AMI_ID" 'ami-[0-9a-f]*' 'an image id (ami-...)'
  form SUBNET_ID "$SUBNET_ID" 'subnet-[0-9a-f]*' 'a subnet id (subnet-...)'
  form SECURITY_GROUP_ID "$SECURITY_GROUP_ID" 'sg-[0-9a-f]*' 'one security group id (sg-...)'
  case $REGION$INSTANCE_TYPE in *[!a-z0-9.-]*) fail "$1: REGION and INSTANCE_TYPE are lower-case letters, digits, '.' and '-'" ;; esac
  case $AMI_ID$SUBNET_ID$SECURITY_GROUP_ID in *[!a-z0-9-]*) fail "$1: AMI_ID, SUBNET_ID and SECURITY_GROUP_ID are ids of lower-case hex digits" ;; esac
  case ${AMI_ID#ami-}${SUBNET_ID#subnet-}${SECURITY_GROUP_ID#sg-} in *[!0-9a-f]*) fail "$1: AMI_ID, SUBNET_ID and SECURITY_GROUP_ID are ids of lower-case hex digits" ;; esac
  case $INSTANCE_PROFILE in *[!A-Za-z0-9_+=,.@-]*) fail "$1: INSTANCE_PROFILE must be the name of an instance profile, or empty for none" ;; esac
  case $CPU_CORES:$THREADS_PER_CORE in
    :) ;;
    *[!0-9:]* | :* | *: | 0*) fail "$1: CPU_CORES and THREADS_PER_CORE are both whole numbers, or both empty for the type's default" ;;
  esac
  case $THREADS_PER_CORE in '' | 1 | 2) ;; *) fail "$1: THREADS_PER_CORE must be 1 or 2, not '$THREADS_PER_CORE'" ;; esac
  case $TENANCY in default | dedicated) ;; *) fail "$1: TENANCY must be default or dedicated, not '$TENANCY'" ;; esac
  case $ROOT_DEVICE in /dev/[a-z]*) ;; *) fail "$1: ROOT_DEVICE must be a device name such as /dev/xvda" ;; esac
  case ${ROOT_DEVICE#/dev/} in *[!a-z0-9]*) fail "$1: ROOT_DEVICE must be a device name such as /dev/xvda" ;; esac
  case $ROOT_GB in *[!0-9]* | 0* | ??????*) fail "$1: ROOT_GB must be a whole number of GB, not '$ROOT_GB'" ;; esac
  case $ROOT_TYPE in gp3 | gp2 | io1 | io2) ;; *) fail "$1: ROOT_TYPE must be gp3, gp2, io1 or io2, not '$ROOT_TYPE'" ;; esac
  case $SHUTDOWN_BEHAVIOR in stop | terminate) ;; *) fail "$1: SHUTDOWN_BEHAVIOR must be stop or terminate, not '$SHUTDOWN_BEHAVIOR'" ;; esac
  case $TERMINATION_PROTECTION in on | off) ;; *) fail "$1: TERMINATION_PROTECTION must be on or off, not '$TERMINATION_PROTECTION'" ;; esac
  for k in TAG_NAME TAG_PURPOSE; do
    eval "v=\$$k"
    case $v in *[!A-Za-z0-9._-]* | -*) fail "$1: $k must be letters, digits, '.', '_' and '-', not '$v'" ;; esac
  done
  case $ACCOUNT_ID in ????????????) ;; *) ACCOUNT_ID=x ;; esac
  case $ACCOUNT_ID in *[!0-9]*) fail "$1: ACCOUNT_ID must be the 12 digits of an AWS account" ;; esac
  for k in APPROVAL_FILE NODE_CONF; do
    eval "v=\$$k"
    case $v in
      '') ;;
      /*[[:space:]]* | *[[:space:]]*) fail "$1: $k must not contain spaces" ;;
      /*) ;;
      *) fail "$1: $k must be an absolute path" ;;
    esac
  done
  # A poweroff of a node whose instance terminates at shutdown deletes it with its root volume:
  # terminate is taken only beside the node's config, and only without its poweroff timers.
  if [ "$SHUTDOWN_BEHAVIOR" = terminate ]; then
    [ -n "$NODE_CONF" ] || fail "$1: SHUTDOWN_BEHAVIOR=terminate needs NODE_CONF, the node's provision config: a poweroff of the node would end the instance"
    [ -r "$NODE_CONF" ] || fail "$1: cannot read NODE_CONF $NODE_CONF"
    for k in IDLE_POWEROFF MAX_UP; do
      v=$(sed -n "s/^$k=//p" "$NODE_CONF" | tail -n 1)
      case $v in '' | off) ;; *) fail "$1: SHUTDOWN_BEHAVIOR=terminate with $k=$v in $NODE_CONF: the node's poweroff would end the instance and delete its root volume; use stop" ;; esac
    done
  fi
}
# form KEY VALUE PATTERN WHAT: the value has the pattern's shape.
form() {
  case $2 in $3) ;; *) fail "$values: $1 must be $4, not '$2'" ;; esac
}

# The arguments of run-instances, one per line (no value has a newline).
run_args() {
  echo ec2
  echo run-instances
  printf '%s\n' --region "$REGION" --count 1 --instance-type "$INSTANCE_TYPE" --image-id "$AMI_ID" --subnet-id "$SUBNET_ID" --security-group-ids "$SECURITY_GROUP_ID"
  printf '%s\n' --placement "Tenancy=$TENANCY"
  [ -z "$CPU_CORES" ] || printf '%s\n' --cpu-options "CoreCount=$CPU_CORES,ThreadsPerCore=$THREADS_PER_CORE"
  [ -z "$INSTANCE_PROFILE" ] || printf '%s\n' --iam-instance-profile "Name=$INSTANCE_PROFILE"
  printf '%s\n' --block-device-mappings "DeviceName=$ROOT_DEVICE,Ebs={VolumeSize=$ROOT_GB,VolumeType=$ROOT_TYPE,Encrypted=true,DeleteOnTermination=true}"
  printf '%s\n' --metadata-options HttpEndpoint=enabled,HttpTokens=required,HttpPutResponseHopLimit=1
  printf '%s\n' --instance-initiated-shutdown-behavior "$SHUTDOWN_BEHAVIOR"
  if [ "$TERMINATION_PROTECTION" = on ]; then echo --disable-api-termination; else echo --enable-api-termination; fi
  tags="{Key=Name,Value=$TAG_NAME}"
  [ -z "$TAG_PURPOSE" ] || tags="$tags,{Key=purpose,Value=$TAG_PURPOSE}"
  printf '%s\n' --tag-specifications "ResourceType=instance,Tags=[$tags]" "ResourceType=volume,Tags=[$tags]"
}
# The command line of run_args, each word that holds a shell character in single quotes.
plan_line() {
  pl=aws
  while IFS= read -r a; do
    case $a in *[!A-Za-z0-9_.,/=:+-]*) a="'$a'" ;; esac
    pl="$pl $a"
  done <<EOF
$(run_args)
EOF
  echo "$pl"
}

mode=${1:-}
values=${2:-}
[ $# -eq 2 ] || usage
case $mode in plan | check | apply) ;; *) usage ;; esac
read_values "$values"
line=$(plan_line)
# The plan's SHA-256 covers the account and the command line. Anything but 64 hex digits (no
# sha256sum, a tool that prints something else) is no plan: an empty one would match any blank
# line of the approval file.
sum=$(printf 'account %s\n%s\n' "$ACCOUNT_ID" "$line" | sha256sum 2>/dev/null | cut -d' ' -f1)
case $sum in
  *[!0-9a-f]* | '') sum_ok= ;;
  ????????????????????????????????????????????????????????????????) sum_ok=1 ;;
  *) sum_ok= ;;
esac
if [ -z "$sum_ok" ] && [ "$mode" != check ]; then
  echo "launch: the plan has no SHA-256 (sha256sum gave '$sum'): nothing is planned or launched" >&2
  [ "$mode" = apply ] && exit 3
  exit 2
fi
token=$(echo "$sum" | cut -c1-32)

if [ "$mode" = plan ]; then
  echo "$line"
  echo "plan account $ACCOUNT_ID (check and apply run only under an identity of this account)"
  echo "plan client-token $token (apply adds --client-token: a second apply of this plan launches no second instance)"
  echo "plan sha256 $sum"
  exit 0
fi

ndrift=0
drift() {
  echo "drift: launch: $1"
  ndrift=$((ndrift + 1))
}
command -v jq >/dev/null 2>&1 || fail "jq is not on PATH: check reads the answers of the AWS CLI with it"
acct=$("$AWS" sts get-caller-identity --query Account --output text 2>/dev/null) ||
  fail "aws sts get-caller-identity failed: no identity to work with"
[ "$acct" = "$ACCOUNT_ID" ] || fail "the identity's account is '$acct', the values name $ACCOUNT_ID: nothing is read or launched"

# The instances that have the tag and are not terminated, as the JSON of describe-instances.
described=$("$AWS" ec2 describe-instances --region "$REGION" --filters "Name=tag:Name,Values=$TAG_NAME" Name=instance-state-name,Values=pending,running,stopping,stopped --output json) ||
  fail "aws ec2 describe-instances failed: no answer about the instance tagged Name=$TAG_NAME"
ids=$(printf '%s\n' "$described" | jq -r '[.Reservations[].Instances[].InstanceId] | join(" ")') ||
  fail "the answer of aws ec2 describe-instances is no JSON of instances"

if [ "$mode" = apply ] && [ -z "$ids" ]; then
  [ -f "$APPROVAL_FILE" ] && grep -qxF "$sum" "$APPROVAL_FILE" || {
    echo "launch: no approval for this plan: $APPROVAL_FILE has no line '$sum' (launch.sh plan prints the plan and its SHA-256; the owner approves it, the operator writes the file)" >&2
    exit 3
  }
  args=$(mktemp) || exit 1
  run_args >"$args"
  set --
  while IFS= read -r a; do set -- "$@" "$a"; done <"$args"
  rm -f "$args"
  # The same token makes EC2 answer a second run-instances of this plan with the first one's
  # instance (two applies at once launch one).
  set -- "$@" --client-token "$token"
  out=$("$AWS" "$@" --output json) || {
    echo "failed: launch: aws ec2 run-instances: the answer is above; check reads what exists" >&2
    exit 1
  }
  new=$(printf '%s\n' "$out" | jq -r '[.Instances[].InstanceId] | join(" ")' 2>/dev/null)
  echo "changed: launch: ${new:-an instance} launched ($INSTANCE_TYPE, $AMI_ID, tag Name=$TAG_NAME, plan sha256 $sum)"
  LAUNCH_NEW=${new:-an instance} exec sh "$0" check "$values"
fi

case $ids in
  '')
    # describe-instances is eventually consistent: an instance launched a moment ago may not be
    # listed yet. Read again with launch.sh check.
    if [ -n "${LAUNCH_NEW:-}" ]; then
      echo "launch: $LAUNCH_NEW launched, not yet visible to describe-instances: run launch.sh check again"
      exit 0
    fi
    drift "no instance tagged Name=$TAG_NAME in $REGION (launch.sh apply launches it, with the owner's approval)"
    echo "$ndrift drift"
    exit 1
    ;;
  *' '*)
    drift "more than one instance tagged Name=$TAG_NAME: $ids"
    echo "$ndrift drift"
    exit 1
    ;;
esac

# One field of the instance, as text (`null` for none).
field() { printf '%s\n' "$described" | jq -r ".Reservations[].Instances[0] | $1"; }
attr() {
  "$AWS" ec2 describe-instance-attribute --region "$REGION" --instance-id "$ids" --attribute "$1" --output json | jq -r ".$2.Value"
}
same() {
  [ "$2" = "$3" ] || drift "$ids: $1 is '$2', want $3"
}
same "the type" "$(field .InstanceType)" "$INSTANCE_TYPE"
same "the image" "$(field .ImageId)" "$AMI_ID"
same "the subnet" "$(field .SubnetId)" "$SUBNET_ID"
same "the security groups" "$(field '[.SecurityGroups[].GroupId] | join(",")')" "$SECURITY_GROUP_ID"
same "the tenancy" "$(field .Placement.Tenancy)" "$TENANCY"
if [ -n "$CPU_CORES" ]; then
  same "the CPU options" "$(field '"\(.CpuOptions.CoreCount) cores, \(.CpuOptions.ThreadsPerCore) per core"')" "$CPU_CORES cores, $THREADS_PER_CORE per core"
fi
p=$(field '.IamInstanceProfile.Arn // "" | sub(".*/"; "")')
same "the instance profile" "${p:-none}" "${INSTANCE_PROFILE:-none}"
same "the metadata options" "$(field '"\(.MetadataOptions.HttpTokens) \(.MetadataOptions.HttpPutResponseHopLimit)"')" "required 1"
same "the purpose tag" "$(field '[.Tags[]? | select(.Key == "purpose") | .Value][0] // ""')" "$TAG_PURPOSE"
vol=$(printf '%s\n' "$described" | jq -r --arg d "$ROOT_DEVICE" '[.Reservations[].Instances[0].BlockDeviceMappings[]? | select(.DeviceName == $d) | .Ebs][0] // {} | "\(.VolumeId // "") \(.DeleteOnTermination)"')
vid=${vol%% *}
if [ -z "$vid" ]; then
  drift "$ids: no volume at $ROOT_DEVICE"
else
  same "the root volume's delete on termination" "${vol#* }" true
  v=$("$AWS" ec2 describe-volumes --region "$REGION" --volume-ids "$vid" --output json | jq -r '.Volumes[0] | "\(.Size) GB \(.VolumeType), encrypted \(.Encrypted)"')
  same "the root volume $vid" "$v" "$ROOT_GB GB $ROOT_TYPE, encrypted true"
fi
same "the shutdown behaviour" "$(attr instanceInitiatedShutdownBehavior InstanceInitiatedShutdownBehavior)" "$SHUTDOWN_BEHAVIOR"
tp=$(attr disableApiTermination DisableApiTermination)
case $tp in true) tp=on ;; false) tp=off ;; esac
same "the termination protection" "$tp" "$TERMINATION_PROTECTION"
echo "instance: $ids, $(field .State.Name)"
if [ "$mode" = apply ] && [ "$ndrift" -gt 0 ]; then
  echo "failed: launch: $ids has the tag Name=$TAG_NAME: apply launches no second instance and changes none; the drift above is changed by hand, or by a new instance after this one is gone" >&2
  echo "$ndrift drift"
  exit 1
fi
echo "$ndrift drift"
[ "$ndrift" -eq 0 ]
