/** 首次引导或确认退出后显示欢迎页，后台恢复账号期间保持已有工作区。 */
export function showsWelcome({ onboarded, configured, ready, recovering, signedIn, withoutAccount }: { onboarded: boolean; configured: boolean; ready: boolean; recovering: boolean; signedIn: boolean; withoutAccount: boolean }) {
  return !onboarded || (configured && ready && !recovering && !signedIn && !withoutAccount)
}
