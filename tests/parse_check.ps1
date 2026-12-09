[void][System.Management.Automation.Language.Parser]::ParseFile('tests/userspace_smoke.ps1',[ref]$null,[ref]$e)
if($e){$e|%{$_.Message};exit 1}else{'parse ok'}