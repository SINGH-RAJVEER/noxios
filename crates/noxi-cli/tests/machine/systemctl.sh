#!/bin/sh
# A stand-in for `systemctl` that keeps the state of each unit in a file of
# its name: `STATE INVOCATION`. What it answers was compared with systemd 261.
# Next to a unit NAME, these files change what it does:
#
#   NAME.broken    it fails when it is started
#   NAME.loops     it starts, fails, and is started again, without end
#   NAME.stuck     it does not stop
#   NAME.limited   it was started too often, and is refused until reset-failed
#   NAME.requires  the units it has Requires= for, one on each line
#   NAME.onstart   a script that runs before it is started
#   NAME.triggers  the units a socket or timer starts, one on each line. The
#                  socket is refused while one of them runs
#
# `onshow` has a number: after so many answers to `show`, onshow.sh runs once.
# A unit in the state `waiting` failed, its failure was reset, and it is started
# again when it was looked at a few times; with NAME.broken that never happens.
# `aliases` has lines of `ALIAS NAME`. What changes a unit is appended to
# `systemctl.log` in the directory above.
cd '@units@' || exit 1
[ "$1" = --no-ask-password ] && shift
verb=$1
shift

# The name systemd uses for what it was asked for.
canonical() {
	name=$1
	case $name in
	*.service | *.socket | *.timer | *.target | *.path | *.mount) ;;
	*) name=$name.service ;;
	esac
	[ -e aliases ] && while read -r alias of; do
		[ "$alias" = "$name" ] && name=$of
	done < aliases
	echo "$name"
}

# The units that start one.
triggers() {
	for file in *.triggers; do
		[ -e "$file" ] && grep -qx "$1" "$file" && echo "${file%.triggers}"
	done
}

# The units with Requires= for one.
dependents() {
	for file in *.requires; do
		[ -e "$file" ] && grep -qx "$1" "$file" && echo "${file%.requires}"
	done
}

describe() {
	unit=$1
	if ! [ -e "$unit" ]; then
		printf 'Id=%s\nNames=%s\nFollowing=\nLoadState=not-found\nActiveState=inactive\nSubState=dead\n\n' "$unit" "$unit"
		return
	fi
	read -r state invocation < "$unit"
	result=success sub=running restarts=0 status=0
	case $state in
	failed)
		result=exit-code sub=failed status=1
		[ -e "$unit.limited" ] && result=start-limit-hit
		;;
	waiting)
		looks=$(($(cat "$unit.looks" 2> /dev/null || echo 0) + 1))
		echo "$looks" > "$unit.looks"
		if [ "$looks" -gt 3 ] && ! [ -e "$unit.broken" ]; then
			state=active
			put "$unit" active "$invocation-again"
		else
			state=activating sub=auto-restart status=1
		fi
		;;
	inactive) sub=dead ;;
	activating) sub=start ;;
	looping)
		# It is seen running and waiting in turn.
		restarts=$(($(cat "$unit.restarts" 2> /dev/null || echo 0) + 1))
		echo "$restarts" > "$unit.restarts"
		if [ $((restarts % 2)) = 0 ]; then
			state=activating sub=auto-restart result=exit-code
		else
			state=active
		fi
		;;
	esac
	names=$unit
	[ -e aliases ] && while read -r alias of; do
		[ "$of" = "$unit" ] && names="$names $alias"
	done < aliases
	printf 'Id=%s\nNames=%s\nFollowing=\nLoadState=loaded\nActiveState=%s\nSubState=%s\nResult=%s\nType=simple\nNRestarts=%s\nExecMainStatus=%s\nInvocationID=%s\nWantedBy=multi-user.target\nRequiredBy=%s\nTriggeredBy=%s\nInactiveExitTimestamp=%s\nFragmentPath=/etc/systemd/system/%s\n\n' \
		"$unit" "$names" "$state" "$sub" "$result" "$restarts" "$status" "$invocation" "$(echo $(dependents "$unit"))" "$(echo $(triggers "$unit"))" "$(cat "$unit.began" 2> /dev/null)" "$unit"
}

put() {
	echo "$2 $3" > "$1"
}

if [ "$verb" = show ]; then
	options=true
	for name; do
		if [ "$options" = true ]; then
			case $name in
			--) options=false && continue ;;
			-p) skip=true && continue ;;
			-*) continue ;;
			esac
			[ -n "$skip" ] && skip= && continue
		fi
		case $name in
		'*')
			for unit in *.service *.socket *.timer; do
				[ -e "$unit" ] && describe "$unit"
			done
			;;
		'')
			echo 'Failed to mangle name: Invalid argument' >&2
			exit 1
			;;
		*@.*)
			echo "Unit name $name is neither a valid invocation ID nor unit name." >&2
			exit 1
			;;
		*) describe "$(canonical "$name")" ;;
		esac
	done
	if [ -e onshow ]; then
		left=$(($(cat onshow) - 1))
		if [ "$left" = 0 ]; then
			rm onshow
			sh ./onshow.sh > /dev/null 2>&1
		else
			echo "$left" > onshow
		fi
	fi
	exit 0
fi

[ "$1" = -- ] && shift
echo "$verb $*" >> ../systemctl.log
code=0

start() {
	read -r state invocation < "$1"
	case $state in active | looping) return 0 ;; esac
	[ -e "$1.requires" ] && for other in $(cat "$1.requires"); do
		if ! (start "$other"); then
			echo "A dependency job for $1 failed. See 'journalctl -xe' for details." >&2
			return 1
		fi
	done
	[ -e "$1.triggers" ] && for other in $(cat "$1.triggers"); do
		read -r state _ < "$other"
		if [ "$state" = active ]; then
			echo "Job for $1 failed. Socket service $other already active, refusing." >&2
			return 1
		fi
	done
	[ -e "$1.onstart" ] && sh "./$1.onstart"
	date -u '+%a %F %T.%6N UTC' > "$1.began"
	invocation=$(($(cat counter) + 1))
	echo "$invocation" > counter
	if [ -e "$1.limited" ]; then
		put "$1" failed "$invocation"
		echo "Job for $1 failed because start of the service was attempted too often." >&2
		return 1
	elif [ -e "$1.loops" ]; then
		put "$1" looping "$invocation"
	elif [ -e "$1.broken" ]; then
		put "$1" failed "$invocation"
		echo "Job for $1 failed because the control process exited with error code." >&2
		return 1
	else
		put "$1" active "$invocation"
	fi
}

# A dependent goes down first, and not along with one that did not run.
stop() {
	read -r state invocation < "$1"
	case $state in active | looping) ;; *) return 0 ;; esac
	for other in $(dependents "$1"); do
		(stop "$other")
	done
	[ -e "$1.stuck" ] || put "$1" inactive "$invocation"
}

for name; do
	unit=$(canonical "$name")
	if ! [ -e "$unit" ]; then
		case $verb in
		stop) echo "Failed to stop $name: Unit $name not loaded." >&2 ;;
		*) echo "Failed to $verb $name: Unit $name not found." >&2 ;;
		esac
		code=5
		continue
	fi
	case $verb in
	start) start "$unit" || code=1 ;;
	stop) stop "$unit" ;;
	restart)
		again=
		for other in $(dependents "$unit"); do
			read -r state _ < "$other"
			[ "$state" = active ] && again="$again $other"
		done
		stop "$unit"
		read -r state invocation < "$unit"
		[ "$state" = active ] && put "$unit" inactive "$invocation"
		start "$unit" || code=1
		for other in $again; do start "$other" || code=1; done
		;;
	reset-failed)
		rm -f "$unit.limited"
		read -r state invocation < "$unit"
		[ "$state" = failed ] && put "$unit" inactive "$invocation"
		;;
	esac
done
exit "$code"
